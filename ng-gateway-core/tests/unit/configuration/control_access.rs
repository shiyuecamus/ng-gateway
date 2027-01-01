//! Verify the exact publication scope on the real single writer. A callback
//! inspects an unrelated installed control route during the actual audit INSERT.
use super::*;
use ng_gateway_domain::domain::{
    app_sub::SubscriptionChange,
    control::{
        access::{Access, Address, Consumer, SetAccess},
        feedback::{Expected, Rule},
    },
};
use ng_gateway_models::{
    identity::{AppId, DeviceId},
    sample::FeedbackBasis,
};
use sea_orm::sqlx::sqlite::SqliteOperation;
use std::sync::{atomic::AtomicU64, mpsc};
use tokio::sync::oneshot;

async fn replace_in_live_channel(size: usize) -> Result<(), Box<dyn StdError>> {
    let directory = TempDir::new()?;
    let settings = Sqlite {
        path: directory.path().join("access.db"),
        max_read_connections: 1,
        ..Sqlite::default()
    };
    let budget = AdmissionByteBudget::try_new(64 * 1024 * 1024)?;
    let (repository, pools) =
        InstalledSqlite::observe_fresh_pools(&settings, budget.clone()).await?;
    let db = InstalledSqlite::fixture_connection(&settings).await?;
    let fixture = Fixture::with_repository(
        Southward::default(),
        &repository,
        db.clone(),
        (&EngineeringSettings::default()).into(),
        None,
    )
    .await?;
    let c = &fixture.coordinator;
    fixture.controls.engineering.store(true, Ordering::Release);
    let other =
        insert_fixture_channel(&db, new_channel("unrelated", serde_json::json!({}))).await?;
    assert_eq!(other, 2);
    ConfigurationRow::seed(&db, other).await?;
    let points = 9 + size.div_ceil(128);
    for sql in [
        "INSERT INTO device(id,channel_id,device_name,device_type) VALUES(1,1,'primary','fixture'),(2,2,'independent','fixture')",
        "INSERT INTO plugin(id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata) VALUES(1,'recipient','recipient','1.0.0','boot','0.0.0-boot',0,'builtin://test','','{}')",
        "WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<128)
         INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy) SELECT n,1,'app'||n,'{}','{}','{}' FROM x",
        "INSERT INTO app_sub(app_id,all_devices) SELECT id,1 FROM app",
        &format!("WITH RECURSIVE x(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM x WHERE n<{points})
         INSERT INTO point(id,device_id,key,name,access_mode,driver_config) SELECT n,1,'k'||n,'Label',2,'{{}}' FROM x"),
        "INSERT INTO point(id,device_id,key,name,access_mode,driver_config) VALUES(10000,2,'secondary','Other',2,'{}')",
        &format!("INSERT INTO control_exposure(device_id,target_kind,target_id,application_id,app_revision,revision,binding_digest)
         SELECT 1,'point',p.id,a.id,1,1,zeroblob(32) FROM point p CROSS JOIN app a
         WHERE p.device_id=1 AND p.id>9 ORDER BY p.id,a.id LIMIT {size}"),
    ] {
        db.execute_unprepared(sql).await?;
    }
    c.reactivate(1, 1).await?;
    c.reactivate(other, 1).await?;
    assert_eq!(fixture.state(1).await?.state, ConfigurationState::Active);
    assert_eq!(
        fixture.state(other).await?.state,
        ConfigurationState::Active
    );
    let index = c.runtime.runtime_index();
    let address = Address {
        channel_id: 1.try_into()?,
        device_id: 1.try_into()?,
        target: ControlObject::Point(9.try_into()?),
    };
    let authority = fixture.editor.authority;
    let before = c.commissioning.control_access(authority, address).await?;
    let apps = (1..=128)
        .map(AppId::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(before.applications.len() == 128 && before.applications.iter().all(|a| !a.granted));
    let existing = Grant {
        device_id: address.device_id,
        target: ControlObject::Point(10.try_into()?),
        app_id: apps[0],
        app_revision: 1_i64.try_into()?,
    };
    assert!(index.authorized(1, before.revision, existing));
    let (send, at_commit) = mpsc::sync_channel(1);
    let observer = Arc::clone(&index);
    let unrelated = DeviceId::try_from(2)?;
    let steps = Arc::new(AtomicU64::new(0));
    let full_reads = fixture.controls.grant_reads.load(Ordering::Acquire);
    let (baseline_rows, baseline_bytes) = (
        fixture.controls.grant_rows.load(Ordering::Acquire),
        fixture.controls.grant_bytes.load(Ordering::Acquire),
    );
    assert_eq!(baseline_rows, size);
    {
        let mut writer = pools.writer.get_sqlite_connection_pool().acquire().await?;
        writer.lock_handle().await?.set_update_hook(move |event| {
            if event.table == "control_exposure_event" && event.operation == SqliteOperation::Insert
            {
                let lock_held = observer.publication.try_lock().is_err();
                let selected = observer
                    .resolve_device_identity(None, Some("independent"))
                    .ok()
                    .is_some_and(|(id, device)| {
                        let Ok(_reader) = observer.channel_gate(other).try_read_owned() else {
                            return false;
                        };
                        id == unrelated
                            && device.channel_id() == other
                            && observer
                                .control_driver(id, &device, Some("independent"))
                                .is_ok()
                            && observer
                                .control_point(id, "secondary")
                                .is_some_and(|entry| entry.meta.point_id == 10000)
                    });
                let _sent = send.try_send((selected, lock_held));
            }
        });
        let mut reader = pools.reader.get_sqlite_connection_pool().acquire().await?;
        let count = Arc::clone(&steps);
        reader
            .lock_handle()
            .await?
            .set_progress_handler(100, move || {
                count.fetch_add(100, Ordering::Relaxed);
                true
            });
    }
    let request = request_input_fixture::input(&c.original, || SetAccess {
        address,
        expected: before.digest,
        applications: apps.clone(),
        reason: "Confirm the current bindings".into(),
        feedback: Some(
            (1..=8)
                .rev()
                .map(|id| Rule {
                    point_key: format!("k{id}"),
                    expected: Expected::Written,
                    basis: FeedbackBasis::SourceGood,
                    tolerance: None,
                    require_change: true,
                    stable_ms: 1,
                    timeout_ms: 1000,
                })
                .collect(),
        ),
    })?;
    let result = c
        .set_access(Arc::clone(&c.commissioning), authority, request)
        .await;
    result.into_parts().value?;
    let (selected, held) = at_commit.try_recv()?;
    pools
        .writer
        .get_sqlite_connection_pool()
        .acquire()
        .await?
        .lock_handle()
        .await?
        .remove_update_hook();
    pools
        .reader
        .get_sqlite_connection_pool()
        .acquire()
        .await?
        .lock_handle()
        .await?
        .remove_progress_handler();
    let reader_steps = steps.load(Ordering::Acquire);
    let reloads = fixture.controls.grant_reads.load(Ordering::Acquire) - full_reads;
    let rows = fixture.controls.grant_rows.load(Ordering::Acquire) - baseline_rows;
    let bytes = fixture.controls.grant_bytes.load(Ordering::Acquire) - baseline_bytes;
    assert_eq!(
        reader_steps, 0,
        "unexpected reader work during target publication"
    );
    let after = c.commissioning.control_access(authority, address).await?;
    assert_eq!(after.feedback.len(), 8);
    assert_eq!(
        after
            .applications
            .iter()
            .filter(|v| v.granted)
            .map(|v| v.id)
            .collect::<Vec<_>>(),
        apps
    );
    for &app_id in &apps {
        assert!(index.authorized(
            1,
            after.revision,
            Grant {
                target: address.target,
                app_id,
                ..existing
            }
        ));
    }
    assert!(index.authorized(1, after.revision, existing));
    exercise_sorted_spans(&fixture, address, existing, &apps, size).await?;
    assert_eq!(
        fixture.controls.grant_reads.load(Ordering::Acquire),
        full_reads
    );
    if size == 1_000 {
        let refreshed = c.commissioning.control_access(authority, address).await?;
        concurrent_scope_withdrawal(
            &fixture,
            &pools.writer,
            &repository,
            address,
            existing,
            refreshed.digest,
        )
        .await?;
    }
    c.shutdown().await?;
    db.close().await?;
    repository.close().await?;
    assert!(!held, "SQLite update held the global application gate");
    assert!(
        selected,
        "unrelated device control was denied by channel A's SQL publication"
    );
    assert_eq!(
        (reloads, rows, bytes),
        (0, 0, 0),
        "one target reread the entire channel"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_reviewed_target_does_not_block_an_unrelated_control() -> Result<(), Box<dyn StdError>>
{
    replace_in_live_channel(1_000).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_reviewed_target_does_not_reload_a_hundred_thousand_grants(
) -> Result<(), Box<dyn StdError>> {
    replace_in_live_channel(100_000).await
}

/// Change the first, middle and last actual SQLite targets. The last row
/// is deliberately partial. Derive every untouched grant from the seed, not
/// from a second projection of the data under test.
async fn exercise_sorted_spans(
    fixture: &Fixture,
    first: Address,
    prior: Grant,
    apps: &[AppId],
    background: usize,
) -> Result<(), Box<dyn StdError>> {
    let c = &fixture.coordinator;
    let authority = fixture.editor.authority;
    let index = c.runtime.runtime_index();
    let mut notices = index.runtime_delta_tx.subscribe();
    let width = apps.len();
    let last = 9 + background.div_ceil(width);
    let coordinate = |id: usize| -> Result<_, Box<dyn StdError>> {
        Ok(ControlObject::Point(i32::try_from(id)?.try_into()?))
    };
    let original = |id: usize| {
        let offset = (id - 9) * width;
        &apps[..(background + width - offset).min(width)]
    };
    for id in [9, 9 + (last - 9) / 2, last] {
        let address = Address {
            target: coordinate(id)?,
            ..first
        };
        let mut review = c.commissioning.control_access(authority, address).await?;
        assert!(review
            .applications
            .iter()
            .filter(|app| app.granted)
            .map(|app| app.id)
            .eq(original(id).iter().copied()));
        let odd = [apps[0], apps[62], apps[127]];
        let even = [apps[1], apps[63], apps[124]];
        let restore_partial = (id == last).then(|| original(id));
        for selection in [even.as_slice(), odd.as_slice(), &[], apps]
            .into_iter()
            .chain(restore_partial)
        {
            let submit = |choices: &[AppId]| {
                request_input_fixture::input(&c.original, || SetAccess {
                    address,
                    expected: review.digest,
                    applications: choices.to_vec(),
                    feedback: None,
                    reason: "Confirm a specific grant range".into(),
                })
            };
            c.set_access(Arc::clone(&c.commissioning), authority, submit(selection)?)
                .await
                .into_parts()
                .value?;
            let RuntimeDelta::PointsChanged {
                updated,
                added,
                removed,
                ..
            } = notices.try_recv()?
            else {
                return Err("target did not notify the installed point".into());
            };
            assert!(added.is_empty() && removed.is_empty());
            assert!(updated
                .iter()
                .map(|point| point.id())
                .eq([i32::try_from(id)?]));
            let current = c.commissioning.control_access(authority, address).await?;
            assert_ne!(current.digest, review.digest);
            assert_eq!(current.revision, review.revision);
            assert_eq!(current.feedback, review.feedback);
            assert!(current
                .applications
                .iter()
                .filter(|app| app.granted)
                .map(|app| app.id)
                .eq(selection.iter().copied()));
            // A conflicting request with the prior review must not write a
            // new audit sequence, notify, or replace the installed span.
            let stale = if selection.is_empty() { apps } else { &[] };
            let rejected = c
                .set_access(Arc::clone(&c.commissioning), authority, submit(stale)?)
                .await
                .into_parts()
                .value;
            assert!(matches!(rejected, Err(NGError::ConfigurationConflict(_))));
            assert_eq!(
                c.commissioning.control_access(authority, address).await?,
                current
            );
            assert!(matches!(notices.try_recv(), Err(TryRecvError::Empty)));
            for row in id.saturating_sub(1).max(9)..=(id + 1).min(last) {
                let target = coordinate(row)?;
                let expected = if row == id { selection } else { original(row) };
                for &app_id in apps {
                    let grant = Grant {
                        target,
                        app_id,
                        ..prior
                    };
                    assert_eq!(
                        index.authorized(1, current.revision, grant),
                        expected.contains(&app_id),
                        "wrong application at row {row}"
                    );
                }
            }
            review = current;
        }
    }
    let initial_revision = 1_u64.try_into()?;
    for id in 9..=last {
        let target = coordinate(id)?;
        for (pos, &app_id) in apps.iter().enumerate() {
            assert_eq!(
                index.authorized(
                    1,
                    initial_revision,
                    Grant {
                        target,
                        app_id,
                        ..prior
                    }
                ),
                pos < original(id).len(),
                "wrong restored grant at {id}/{pos}"
            );
        }
    }
    Ok(())
}

/// The subscription writer enters after the reviewed SQL started but before
/// publication of its original result. A stale projection must never revive app 1.
async fn concurrent_scope_withdrawal(
    fixture: &Fixture,
    writer: &DatabaseConnection,
    repository: &SqliteRepository,
    address: Address,
    existing: Grant,
    expected: [u8; 32],
) -> Result<(), Box<dyn StdError>> {
    let c = &fixture.coordinator;
    let index = c.runtime.runtime_index();
    let (observed, inserted) = oneshot::channel();
    let (resume, resumed) = mpsc::sync_channel(1);
    let mut wake = Some(observed);
    let paused = Arc::new(AtomicBool::new(false));
    let retired = Arc::clone(&paused);
    let allowance = TimeDuration::from_secs(5);
    {
        let mut connection = writer.get_sqlite_connection_pool().acquire().await?;
        connection
            .lock_handle()
            .await?
            .set_update_hook(move |event| {
                if event.table == "control_exposure_event"
                    && event.operation == SqliteOperation::Insert
                {
                    let rendezvous = wake.take().is_some_and(|signal| signal.send(()).is_ok())
                        && resumed.recv_timeout(allowance).is_ok();
                    retired.store(rendezvous, Ordering::Release);
                }
            });
    }
    let retained = AppId::try_from(2)?;
    let request = request_input_fixture::input(&c.original, || SetAccess {
        address,
        expected,
        applications: vec![existing.app_id, retained],
        feedback: None,
        reason: "Review while retiring an application".into(),
    })?;
    let subscriptions = repository.app_subscriptions();
    let row = subscriptions
        .find_by_app_id(1)
        .await?
        .ok_or("missing application")?;
    let guard_reads = fixture.controls.grant_reads.load(Ordering::Acquire);
    let update = c.set_access(
        Arc::clone(&c.commissioning),
        fixture.editor.authority,
        request,
    );
    let withdraw = async {
        time::timeout(allowance, inserted).await??;
        let publication = time::timeout(allowance, index.begin_application_change()).await??;
        let fenced = index.channel_gate(1).try_read_owned().is_err();
        resume.send(())?;
        let app = subscriptions
            .commit(
                SubscriptionChange::Delete { id: row.id },
                fixture.receiving.clone(),
                None,
            )
            .await?;
        index.restrict_grants(Some(app), |_| false);
        drop(publication);
        assert!(fenced, "the changed channel was not held through the write");
        Ok::<_, Box<dyn StdError>>(app)
    };
    let (result, retired) = tokio::join!(update, withdraw);
    writer
        .get_sqlite_connection_pool()
        .acquire()
        .await?
        .lock_handle()
        .await?
        .remove_update_hook();
    result.into_parts().value?;
    assert_eq!(retired?, 1);
    assert!(paused.load(Ordering::Acquire));
    assert_eq!(
        fixture.controls.grant_reads.load(Ordering::Acquire),
        guard_reads + 1
    );
    let stored = c
        .commissioning
        .control_access(fixture.editor.authority, address)
        .await?;
    assert!(stored
        .applications
        .iter()
        .all(|app| app.id != existing.app_id));
    assert!(stored
        .applications
        .iter()
        .any(|app| app.id == retained && app.granted));
    for target in [address.target, existing.target] {
        assert!(!index.authorized(1, stored.revision, Grant { target, ..existing }));
        assert!(index.authorized(
            1,
            stored.revision,
            Grant {
                target,
                app_id: retained,
                ..existing
            }
        ));
    }
    Ok(())
}

#[test]
fn grant_replacement_is_bounded_ordered_and_cannot_cross_an_action_or_revision(
) -> Result<(), Box<dyn StdError>> {
    let budget = AdmissionByteBudget::try_new(8192)?;
    let root = budget.used_bytes();
    let revision = 1_u64.try_into()?;
    let device_id = 1.try_into()?;
    let point = ControlObject::Point(2.try_into()?);
    let prefix = Grant {
        device_id,
        target: ControlObject::Point(1.try_into()?),
        app_id: 1.try_into()?,
        app_revision: 1_i64.try_into()?,
    };
    let suffix = Grant {
        target: ControlObject::Action(2.try_into()?),
        ..prefix
    };
    // A rejected activation must return the original allocation, even before publication.
    let overflow = Grants::new(
        revision,
        Buffer::try_new(&budget, 2, |i| [suffix, prefix][i])?,
        budget.clone(),
        1,
    );
    assert!(matches!(overflow, Err(NGError::DataAdmission)));
    assert_eq!(budget.used_bytes(), root);
    let mut set = Grants::new(
        revision,
        Buffer::try_new(&budget, 2, |i| [suffix, prefix][i])?,
        budget.clone(),
        5,
    )?;
    assert_eq!(&*set.entries, &[prefix, suffix]);
    let mut access = Access {
        address: Address {
            channel_id: 1.try_into()?,
            device_id,
            target: point,
        },
        revision,
        name: "write".into(),
        applications: (1..=4)
            .map(|id| {
                Ok::<_, Box<dyn StdError>>(Consumer {
                    id: AppId::try_from(id)?,
                    name: id.to_string(),
                    revision: prefix.app_revision,
                    granted: true,
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        feedback: Vec::new(),
        feedback_stale: false,
        digest: [7; 32],
    };
    let initial = budget.used_bytes();
    assert!(matches!(
        set.replace_target(&access, true),
        Err(NGError::DataAdmission)
    ));
    access.applications[3].granted = false;
    let held = budget
        .reserve(budget.limit() - initial)
        .ok_or("missing original budget")?;
    assert!(set.replace_target(&access, true).is_err());
    drop(held);
    assert_eq!(&*set.entries, &[prefix, suffix]);
    assert_eq!(budget.used_bytes(), initial);
    assert!(set.replace_target(&access, true)?);
    assert_eq!(set.entries.len(), 5);
    assert!(set.entries.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(!set.replace_target(&access, true)?);
    let allocation = set.entries.as_ptr();
    let capacity = budget.used_bytes();
    access.applications[0].granted = false;
    assert!(set.replace_target(&access, true)?);
    assert_eq!(set.entries.len(), 4);
    assert_eq!(set.entries[1].app_id, AppId::try_from(2)?);
    access.applications[3].granted = true;
    assert!(set.replace_target(&access, true)?);
    assert_eq!(set.entries[3].app_id, AppId::try_from(4)?);
    access.applications[1].granted = false;
    access.applications[0].granted = true;
    assert!(set.replace_target(&access, true)?);
    let prior = set.entries.to_vec();
    assert_eq!(prior[1].app_id, AppId::try_from(1)?);
    access.revision = 2_u64.try_into()?;
    assert!(set.replace_target(&access, true).is_err());
    access.revision = revision;
    access.feedback_stale = true;
    assert!(set.replace_target(&access, true).is_err());
    access.feedback_stale = false;
    access.applications.swap(0, 1);
    assert!(set.replace_target(&access, true).is_err());
    assert_eq!(&*set.entries, prior);
    access.applications.swap(0, 1);
    assert!(set.replace_target(&access, false)?);
    assert_eq!(&*set.entries, &[prefix, suffix]);
    assert_eq!(set.entries.as_ptr(), allocation);
    assert_eq!(budget.used_bytes(), capacity);
    drop(set);
    assert_eq!(budget.used_bytes(), root);
    Ok(())
}
