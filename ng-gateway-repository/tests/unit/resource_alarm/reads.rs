//! Real installed quota alarm read model over the original SQLite schema.

use super::statement;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    authentication::{AuthenticatedPrincipal, AuthenticatedSessionLease},
    domain::{
        auth::Claims,
        resource_alarm::{
            AppAlarmClock, QuotaAlarm, QuotaAlarmPhase, QuotaAlarmRuleEdit, QuotaAlarmScope,
        },
        resource_quota::QuotaAmount,
    },
    error::{
        storage::{StorageError, WriterError},
        NGError,
    },
    ports::runtime_quotas::QuotaPublicationGrant,
};
use ng_gateway_sdk::{admission::ByteBudget as SessionBudget, cancellation::Authority};
use ng_gateway_test_support::sqlite::{database_cause, InstalledSqlite};
use sea_orm::{ConnAcquireErr, ConnectionTrait, DbErr};
use serde_json::json;
use std::{error::Error as StdError, slice, sync::Arc, time::Duration};
use tokio::{sync::watch, time};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn StdError + Send + Sync>>;

fn alarm_grant(revision: i64) -> TestResult<QuotaPublicationGrant> {
    let session = Arc::new(AuthenticatedSessionLease {
        principal: AuthenticatedPrincipal {
            user_id: 1,
            claims: Claims {
                jti: Uuid::nil().to_string(),
                sub: "alarm-test".into(),
                iss: "alarm-test".into(),
                aud: None,
                exp: 0,
                nbf: 0,
                iat: 0,
                user_id: "1".into(),
                username: "alarm-test".into(),
                access_token_expire: 0,
            },
            credential_generation: 1,
            bootstrap_required: false,
        },
        cancellation: Authority::new(SessionBudget::try_new(64 * 1024)?)?,
    });
    let (_, policy) = watch::channel(1);
    Ok(QuotaPublicationGrant::new(session, policy, revision))
}

/// Exercise retained archive keysets, exact scope, real persisted events and SQLite failure.
#[tokio::test]
async fn archived_reads_keep_scope() -> TestResult {
    let fixture = InstalledSqlite::new().await?;
    let (repository, installed_reader) =
        InstalledSqlite::open_at_with_reader_pool(fixture.path()).await?;
    let db = InstalledSqlite::fixture_connection(&InstalledSqlite::config(fixture.path())?).await?;
    let reader = repository.quota_alarm_reader();
    assert!(reader.archived_apps(None).await?.scopes.is_empty());
    {
        // The owner must wait behind the actual installed pool's only member.
        let member = installed_reader
            .get_sqlite_connection_pool()
            .acquire()
            .await?;
        let mut pending = Box::pin(reader.rules(QuotaAlarmScope::ExtensionStore));
        assert!(time::timeout(Duration::from_millis(20), &mut pending)
            .await
            .is_err());
        drop(member);
        let rules = time::timeout(Duration::from_secs(2), pending).await??;
        assert_eq!(rules.len(), 9);
    }
    db.execute_raw(statement(
        "INSERT INTO plugin
              (id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata)
         VALUES (1,'alarm fixture','alarm_fixture','1.0.0','boot','0.0.0-boot',0,
                 'builtin://alarm_fixture','','{}')",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM ids WHERE id<23)
         INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy)
         SELECT id,1,'fixture-'||id,'{}','{}','{}' FROM ids",
        [],
    ))
    .await?;

    let first_scope = QuotaAlarmScope::NorthwardAppQueue { app_id: 1 };
    let other_scope = QuotaAlarmScope::NorthwardAppQueue { app_id: 2 };
    let retained_scope = QuotaAlarmScope::NorthwardAppQueue { app_id: 23 };
    let first_rules = reader.rules(first_scope).await?;
    let first_rule = first_rules.first().ok_or("missing first app rule")?;
    assert_eq!(first_rules.len(), 5);
    assert_eq!(reader.rules(retained_scope).await?.len(), 5);

    // Seed only inert retained metadata using the real record fields and boot constraints.
    let opened = DateTime::<Utc>::from_timestamp_millis(1_000).ok_or("invalid test clock")?;
    let id = Uuid::from_u128(7);
    let alarm = QuotaAlarm {
        id,
        rule_id: first_rule.id,
        rule_revision: first_rule.revision,
        owner_id: Uuid::from_u128(9),
        phase: QuotaAlarmPhase::Recovered,
        pressure_started_at_uptime_ms: QuotaAmount(0),
        recovery: None,
        recovered_with_successful_handoffs: None,
        opened_at: opened,
        updated_at: opened,
        acknowledged_by: None,
        silenced_until: None,
    };
    db.execute_raw(statement(
        "INSERT INTO quota_alarm(id,rule_id,active,revision,opened_at_ms,record)
         VALUES (?,?,0,1,?,?)",
        [
            id.to_string().into(),
            first_rule.id.into(),
            opened.timestamp_millis().into(),
            serde_json::to_string(&alarm)?.into(),
        ],
    ))
    .await?;
    for (sequence, phase) in [(2i32, "RECOVERED"), (1, "FIRING")] {
        db.execute_raw(statement(
            "INSERT INTO quota_alarm_event(sequence,alarm_id,recorded_at_ms,event) VALUES (?,?,?,?)",
            [
                sequence.into(),
                id.to_string().into(),
                opened.timestamp_millis().into(),
                json!({"kind":"observer","phase":phase,"appId":1}).to_string().into(),
            ],
        ))
        .await?;
    }

    assert_eq!(
        reader.latest(first_scope).await?.as_slice(),
        slice::from_ref(&alarm)
    );
    assert!(reader.latest(other_scope).await?.is_empty());
    assert!(reader.app_installed(1).await?);
    let clock = AppAlarmClock {
        id: Uuid::from_u128(11),
        elapsed_ms: 90,
        persistence_unavailable: false,
    };
    db.execute_raw(statement(
        "INSERT INTO quota_alarm_app_sample (
             app_id, monitor_id, monitor_elapsed_ms, sampled_at_ms, history_saturated,
             owner_id, policy_revision, owner_uptime_ms, refusals_total, progress_handoffs
         ) VALUES (1,?,80,1000,1,?,2,25,'0','3')",
        [
            clock.id.to_string().into(),
            alarm.owner_id.to_string().into(),
        ],
    ))
    .await?;
    let live = Some((alarm.owner_id, QuotaAmount(2)));
    let health = reader.app_health(1, Some(clock), live).await?;
    assert_eq!(health.sampled_at, Some(opened));
    assert!(health.current && health.source_available && health.history_saturated);
    assert_eq!(health.sample_age_ms, Some(QuotaAmount(10)));
    let wrong_revision = reader
        .app_health(1, Some(clock), Some((alarm.owner_id, QuotaAmount(3))))
        .await?;
    assert!(!wrong_revision.current && !wrong_revision.source_available);
    let old_monitor = AppAlarmClock {
        id: Uuid::from_u128(12),
        ..clock
    };
    let old = reader.app_health(1, Some(old_monitor), live).await?;
    assert!(!old.current && old.source_available && old.sample_age_ms.is_none());
    let storage_fault = AppAlarmClock {
        persistence_unavailable: true,
        ..clock
    };
    let unavailable = reader.app_health(1, Some(storage_fault), live).await?;
    assert!(!unavailable.current && unavailable.persistence_unavailable);

    let deletion = repository.app_deletion();
    let writer = repository.quota_alarm_writer();
    let grant = alarm_grant(1)?;
    for app_id in 1..=22 {
        let scope = QuotaAlarmScope::NorthwardAppQueue { app_id };
        let rules = reader.rules(scope).await?;
        let rule = rules.first().ok_or("missing quota alarm scope")?;
        let edit = QuotaAlarmRuleEdit {
            rule_id: rule.id,
            expected_revision: rule.revision,
            enabled: rule.enabled,
            high_threshold: rule.high_threshold - 1,
            clear_threshold: rule.clear_threshold,
            fire_after_ms: rule.fire_after_ms,
            recover_after_ms: rule.recover_after_ms,
        };
        writer.edit_rule(scope, edit, 1, &grant).await?;
        deletion.delete(app_id).await?;
    }
    drop(reader);
    drop(deletion);
    drop(writer);
    repository.close().await?;

    let repository = fixture.open_repository().await?;
    let reader = repository.quota_alarm_reader();
    let first = reader.archived_apps(None).await?;
    let scopes = first
        .scopes
        .iter()
        .map(|item| item.app_id)
        .collect::<Vec<_>>();
    assert_eq!(scopes, (3..=22).rev().collect::<Vec<_>>());
    assert_eq!(first.next_before_app_id, Some(3));
    let last = reader.archived_apps(first.next_before_app_id).await?;
    assert_eq!(
        last.scopes
            .iter()
            .map(|item| item.app_id)
            .collect::<Vec<_>>(),
        [2, 1]
    );
    assert_eq!(last.scopes[0].last_alarm_opened_at, None);
    assert_eq!(last.scopes[1].last_alarm_opened_at, Some(opened));
    assert_eq!(last.next_before_app_id, None);

    assert_eq!(reader.latest(first_scope).await?, [alarm]);
    assert!(!reader.app_installed(1).await?);
    assert!(reader.app_installed(23).await?);
    let archived_health = reader.app_health(1, Some(clock), live).await?;
    assert!(!archived_health.current && !archived_health.source_available);
    assert!(archived_health.sampled_at.is_none());
    assert!(matches!(
        reader.latest(QuotaAlarmScope::NorthwardAppQueue { app_id: 99 }).await,
        Err(NGError::StorageError(StorageError::EntityNotFound(ref reason)))
            if reason == "Application quota alarm scope"
    ));
    let events = reader.events(first_scope, id).await?;
    assert_eq!(
        events
            .iter()
            .map(|entry| entry.sequence.0)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(events[0].event["phase"], "FIRING");
    assert_eq!(events[1].event["phase"], "RECOVERED");
    assert!(reader.events(other_scope, id).await?.is_empty());

    let rules = reader.rules(first_scope).await?;
    assert_eq!(rules.len(), 5);
    let events = reader.rule_events(first_scope, first_rule.id).await?;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].event["previous"]["highThreshold"],
        first_rule.high_threshold
    );
    assert_eq!(
        events[0].event["next"]["highThreshold"],
        first_rule.high_threshold - 1
    );
    assert!(reader
        .rule_events(other_scope, first_rule.id)
        .await?
        .is_empty());
    assert!(matches!(
        reader.rules(QuotaAlarmScope::NorthwardAppQueue { app_id: 99 }).await,
        Err(NGError::StorageError(StorageError::EntityNotFound(ref reason)))
            if reason == "Application quota alarm scope"
    ));

    let writer = repository.quota_alarm_writer();
    let closed_edit = QuotaAlarmRuleEdit {
        rule_id: first_rule.id,
        expected_revision: first_rule.revision,
        enabled: first_rule.enabled,
        high_threshold: first_rule.high_threshold,
        clear_threshold: first_rule.clear_threshold,
        fire_after_ms: first_rule.fire_after_ms,
        recover_after_ms: first_rule.recover_after_ms,
    };
    repository.close().await?;
    assert!(matches!(
        writer.edit_rule(first_scope, closed_edit, 1, &grant).await,
        Err(NGError::StorageError(StorageError::Writer(
            WriterError::Unavailable
        )))
    ));
    assert!(matches!(
        reader.events(first_scope, id).await,
        Err(NGError::StorageError(error)) if matches!(database_cause(&error),
            Some(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)))
    ));
    assert!(matches!(
        reader.latest(first_scope).await,
        Err(NGError::StorageError(error)) if matches!(database_cause(&error),
            Some(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)))
    ));
    assert!(matches!(
        reader.app_installed(1).await,
        Err(error) if matches!(database_cause(&error),
            Some(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)))
    ));
    Ok(())
}
