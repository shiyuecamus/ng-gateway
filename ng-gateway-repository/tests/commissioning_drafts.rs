//! Use the production SQLite writer and actual session checks; no live channel is needed.

use chrono::Utc;
use ng_gateway_domain::{
    authentication::SessionProof,
    domain::commissioning::{
        candidate::{CandidateFilter, Intent, Range, Selection, SelectionChange},
        inventory::Request as Inventory,
        limits::CommissioningSettings,
        verification::{Fact, Query as VerifyQuery, Recheck, Scope, Start},
        Authority, Device, DraftVersion, Edit, List, NewDraft, PageRequest, Source, Target,
    },
    enums::common::AccessMode,
    error::{engineering::EngineeringError, NGError},
};
use ng_gateway_models::{
    commissioning::{
        Coverage, Disposition, Entry, EntryKind, EvidenceKind, Protocol, SourceKind,
        VerificationState,
    },
    sample::PointSample,
    value::data_type::DataType,
    value::NGValue,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::sdk::{SDK_BOOT_CONTRACT, SDK_VERSION};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    raw_sql, ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait,
};
use serde_json::{json, value::RawValue};
use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Only the independent test connection seeds identities. The port revalidates the actual rows.
async fn account(db: &DatabaseConnection, id: i32) -> Result<Authority, Box<dyn Error>> {
    let now = Utc::now().timestamp();
    let expires_at = now + 300;
    let session_id = Uuid::new_v4();
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO user(id,username,password,nickname,status) VALUES(?,?,'unused','Operator',0)",
        [id.into(), format!("operator{id}").into()],
    ))
    .await?;
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE auth_user_state SET bootstrap_required=0 WHERE user_id=?",
        [id.into()],
    ))
    .await?;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO auth_session(session_id,request_id,user_id,credential_generation,created_at,expires_at) VALUES(?,?,?,1,?,?)",
        [session_id.to_string().into(),Uuid::new_v4().to_string().into(),id.into(),now.into(),expires_at.into()])).await?;
    let policy_revision = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT revision FROM auth_policy_state",
        ))
        .await?
        .ok_or("no policy")?
        .try_get("", "revision")?;
    Ok(Authority {
        session: SessionProof {
            session_id,
            user_id: id,
            generation: 1,
            expires_at,
        },
        policy_revision,
        deadline: None,
    })
}

fn start() -> NewDraft {
    NewDraft {
        restore: None,
        request_id: Uuid::new_v4(),
        protocol: Protocol::Iec104,
        channel_id: None,
        device_id: None,
        target: Target {
            restoration: None,
            channel: None,
            devices: vec![Device {
                local_ref: "station".into(),
                device_id: None,
                name: "Station".into(),
                device_type: "RTU".into(),
                driver_config: Some(json!({"ca":4660})),
            }],
        },
    }
}

fn source(id: Uuid, count: usize) -> Edit {
    Edit::BeginSource(Source {
        retired: 0,
        id,
        kind: SourceKind::Observation,
        label: "Existing traffic".into(),
        digest: [42; 32],
        asset: None,
        coverage: Coverage {
            complete: true,
            ..Coverage::default()
        },
        entries: count,
        created_ms: Utc::now().timestamp_millis(),
    })
}

fn candidate(ioa: u32) -> Entry {
    Entry {
        native_id: format!("4660:{ioa}:1"),
        parent: "4660".into(),
        label: format!("Local_{ioa}"),
        purpose: EntryKind::Point,
        key: Some(format!("signal_{ioa}")),
        data_type: Some(DataType::Boolean),
        unit: None,
        readable: true,
        writable: false,
        configuration: json!({"typeId":1,"ioa":ioa}),
        sample: None,
        unavailable: None,
    }
}

fn page(version: DraftVersion, source_id: Uuid) -> PageRequest {
    PageRequest {
        version,
        source_id,
        after: 0,
        filter: CandidateFilter::default(),
        count: 2,
        bytes: 4096,
    }
}

fn choose() -> Selection {
    Selection {
        reconciled: None,
        device_ref: "station".into(),
        intent: Intent::Add,
        name: None,
        key: None,
        data_type: None,
        access: None,
        unit: None,
        scale: None,
        offset: None,
        negate: None,
        write_binding: None,
        feedback: Vec::new(),
        applications: vec![],
    }
}

async fn count(db: &DatabaseConnection, sql: &str) -> Result<i64, Box<dyn Error>> {
    Ok(db
        .query_one_raw(Statement::from_string(DatabaseBackend::Sqlite, sql))
        .await?
        .ok_or("missing count")?
        .try_get_by_index(0)?)
}

#[tokio::test]
async fn sealed_pages_survive_restart_without_installing_anything() -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repo, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let actor = account(&db, 43).await?;
    let limits = Arc::new(CommissioningSettings::default());
    let store = repo.commissioning_store(Arc::clone(&limits));
    let mut request = start();
    let v = store.create(actor, request.clone()).await?;
    assert_eq!(store.create(actor, request.clone()).await?, v);
    request.protocol = Protocol::OpcUa;
    assert!(matches!(
        store.create(actor, request).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    let id = Uuid::new_v4();
    store.edit(actor, v, source(id, 3)).await?;
    let first = || Edit::Append {
        source_id: id,
        after: 0,
        rows: vec![candidate(100), candidate(101)],
    };
    store.edit(actor, v, first()).await?;
    assert!(store.sources(actor, v).await?.is_empty());
    assert!(matches!(
        store.entries(actor, page(v, id)).await,
        Err(NGError::Engineering(EngineeringError::NotFound(
            "commissioning record"
        )))
    ));
    assert!(matches!(
        store.edit(actor, v, Edit::Seal(id)).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        store.edit(actor, v, first()).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    store
        .edit(
            actor,
            v,
            Edit::Append {
                source_id: id,
                after: 2,
                rows: vec![candidate(110)],
            },
        )
        .await?;
    let sealed = store.edit(actor, v, Edit::Seal(id)).await?;
    assert_eq!(sealed.revision, v.revision + 1);
    assert!(matches!(
        store.entries(actor, page(v, id)).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    let rows = store.entries(actor, page(sealed, id)).await?;
    assert_eq!(rows.more_after, Some(2));
    assert_eq!(rows.entries[1].1, candidate(101));
    let mut end = page(sealed, id);
    end.after = 2;
    assert_eq!(
        store.entries(actor, end).await?.entries,
        [(3, candidate(110), None)]
    );
    let range = Range::Matching {
        filter: CandidateFilter {
            parent: Some("4660".into()),
            search: Some("_1".into()),
            ..CandidateFilter::default()
        },
        except: vec![2],
    };
    let mut write = choose();
    write.access = Some(AccessMode::ReadWrite);
    let select = |choice| {
        Edit::Select(SelectionChange {
            source_id: id,
            range: range.clone(),
            selection: Some(choice),
        })
    };
    assert!(matches!(
        store.edit(actor, sealed, select(write)).await,
        Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
    ));
    let selected = store.edit(actor, sealed, select(choose())).await?;
    assert_eq!(store.draft(actor, v.draft_id).await?.selected, 2);
    let mut replaced = start().target;
    replaced.devices[0].driver_config = Some(json!({"ca":8888}));
    for changed in [Target::default(), replaced] {
        assert!(matches!(
            store.edit(actor, selected, Edit::Target(changed)).await,
            Err(NGError::ConfigurationConflict(_))
        ));
        let unchanged = store.draft(actor, selected.draft_id).await?;
        assert_eq!(unchanged.version, selected);
        assert_eq!(unchanged.target, start().target);
        assert_eq!(unchanged.selected, 2);
    }
    assert_eq!(count(&db,"SELECT (SELECT count(*) FROM point)+(SELECT count(*) FROM channel)+(SELECT count(*) FROM device)+(SELECT count(*) FROM action)").await?,0);
    drop(store);
    db.close().await?;
    repo.close().await?;
    let resumed = installed.open_repository().await?;
    let store = resumed.commissioning_store(limits);
    let mut query = page(selected, id);
    query.filter.selected_only = true;
    let selected_rows = store.entries(actor, query).await?;
    assert_eq!(
        selected_rows.entries,
        [
            (1, candidate(100), Some(choose())),
            (3, candidate(110), Some(choose()))
        ]
    );
    assert_eq!(store.sources(actor, selected).await?[0].entries, 3);
    store.edit(actor, selected, Edit::Close).await?;
    assert!(store
        .drafts(
            actor,
            ng_gateway_domain::domain::commissioning::List::Recent
        )
        .await?
        .items
        .is_empty());
    drop(store);
    resumed.close().await?;
    Ok(())
}

#[tokio::test]
async fn foreign_accounts_stale_concurrent_edits_and_revoked_sessions_fail_closed(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repo, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let foreign = account(&db, 44).await?;
    let actor = account(&db, 45).await?;
    let foreign = Authority {
        policy_revision: actor.policy_revision,
        ..foreign
    };
    let store = repo.commissioning_store(Arc::new(CommissioningSettings::default()));
    let v = store.create(actor, start()).await?;
    assert!(matches!(
        store.draft(foreign, v.draft_id).await,
        Err(NGError::Engineering(EngineeringError::NotFound(
            "commissioning record"
        )))
    ));
    assert!(matches!(
        store.edit(foreign, v, Edit::Close).await,
        Err(NGError::Engineering(EngineeringError::NotFound(
            "commissioning record"
        )))
    ));
    let (a, b) = tokio::join!(
        store.edit(actor, v, Edit::Target(start().target)),
        store.edit(actor, v, Edit::Target(Target::default()))
    );
    assert!(matches!(
        (&a, &b),
        (Ok(_), Err(NGError::ConfigurationConflict(_)))
            | (Err(NGError::ConfigurationConflict(_)), Ok(_))
    ));
    let updated = a.or(b)?;
    let mut secret = start().target;
    secret.devices[0].driver_config = Some(json!({"userIdentity":{"password":"do-not-persist"}}));
    assert!(store
        .edit(actor, updated, Edit::Target(secret))
        .await
        .is_err());
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "UPDATE auth_session SET revoked_at=unixepoch() WHERE user_id=45",
    ))
    .await?;
    assert!(matches!(
        store.edit(actor, updated, Edit::Close).await,
        Err(NGError::Authentication(_))
    ));
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM commissioning_draft WHERE state='editing' AND revision=2"
        )
        .await?,
        1
    );
    drop(store);
    db.close().await?;
    repo.close().await?;
    Ok(())
}

/// Large directory selection must stay in SQLite and preserve one row's overrides.
#[tokio::test]
async fn six_figure_snapshot_bulk_selection_respects_exclusions_and_single_edits(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repo, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let actor = account(&db, 52).await?;
    let limits = CommissioningSettings {
        max_candidates: 100_000,
        ..CommissioningSettings::default()
    };
    let store = repo.commissioning_store(Arc::new(limits));
    let v = store.create(actor, start()).await?;
    let id = Uuid::new_v4();
    let started = Instant::now();
    store.edit(actor, v, source(id, 100_000)).await?;
    for after in (0..100_000).step_by(1000) {
        let entries = (after + 1..=after + 1000).map(candidate).collect();
        store
            .edit(
                actor,
                v,
                Edit::Append {
                    source_id: id,
                    after,
                    rows: entries,
                },
            )
            .await?;
    }
    let sealed = store.edit(actor, v, Edit::Seal(id)).await?;
    let stored = started.elapsed();
    assert!(matches!(
        store.edit(actor, sealed, source(Uuid::new_v4(), 1)).await,
        Err(NGError::Engineering(EngineeringError::Limit {
            resource: "draft_candidates",
            requested: 100001,
            maximum: 100000
        }))
    ));
    let mut named = choose();
    named.name = Some("Preserved".into());
    let selected = store
        .edit(
            actor,
            sealed,
            Edit::Select(SelectionChange {
                source_id: id,
                range: Range::Rows {
                    ordinals: vec![99_999],
                },
                selection: Some(named.clone()),
            }),
        )
        .await?;
    let budget = ByteBudget::try_new(128 * 1024 * 1024)?;
    let empty = budget.used_bytes();
    // A prefix row is one position before the first selected item. SQLite
    // would resolve index -1 to the selected tail if the offset were unchecked.
    assert_eq!(
        count(&db, "SELECT length(positions) FROM commissioning_intent").await?,
        3
    );
    let mut sparse = page(selected, id);
    sparse.after = 99_997;
    let sparse = store.entries(actor, sparse).await?;
    assert_eq!(sparse.entries[0].0, 99_998);
    assert!(sparse.entries[0].2.is_none());
    assert_eq!(sparse.entries[1].0, 99_999);
    assert_eq!(sparse.entries[1].2.as_ref(), Some(&named));
    let mut only = page(selected, id);
    only.filter.selected_only = true;
    let only = store.entries(actor, only).await?;
    assert_eq!(only.entries.len(), 1);
    assert_eq!(only.entries[0].0, 99_999);
    assert!(only.more_after.is_none());
    let inspect = || Inventory {
        version: selected,
        source_id: id,
        device_ref: "station".into(),
    };
    // Abort after admission. A partially traversed source cannot occupy a retained index.
    assert!(tokio::time::timeout(
        Duration::from_millis(1),
        store.inventory(actor, inspect(), budget.clone())
    )
    .await
    .is_err());
    assert_eq!(budget.used_bytes(), empty);
    let started = Instant::now();
    let inventory = store.inventory(actor, inspect(), budget.clone()).await?;
    let compared = started.elapsed();
    assert_eq!(inventory.counts.len(), 1);
    assert_eq!(inventory.counts.get(&Disposition::New), Some(&100000));
    assert_eq!(inventory.unseen, 0);
    assert!(budget.used_bytes() > empty && budget.used_bytes() < empty + 4 * 1024 * 1024);
    let filter = CandidateFilter {
        inventory_id: Some(inventory.inventory_id),
        disposition: Some(Disposition::New),
        ..Default::default()
    };
    let mut last_page = page(selected, id);
    last_page.filter = filter.clone();
    last_page.after = 99998;
    let view = store.entries(actor, last_page.clone()).await?;
    assert_eq!(view.entries.len(), 2);
    assert_eq!(view.marks.len(), 2);
    assert_eq!(view.marks[&100000].category, Disposition::New);
    let mut altered = actor;
    altered.policy_revision += 1;
    assert!(store.entries(altered, last_page.clone()).await.is_err());
    let mut wrong = choose();
    wrong.device_ref = "not-the-compared-target".to_owned();
    assert!(matches!(
        store
            .edit(
                actor,
                selected,
                Edit::Select(SelectionChange {
                    source_id: id,
                    range: Range::Matching {
                        filter: filter.clone(),
                        except: vec![]
                    },
                    selection: Some(wrong),
                })
            )
            .await,
        Err(NGError::ConfigurationConflict(_))
    ));
    let bulk = Instant::now();
    let latest = store
        .edit(
            actor,
            selected,
            Edit::Select(SelectionChange {
                source_id: id,
                range: Range::Matching {
                    filter,
                    except: vec![1, 100_000],
                },
                selection: Some(choose()),
            }),
        )
        .await?;
    let applied = bulk.elapsed();
    assert_eq!(budget.used_bytes(), empty);
    last_page.version = latest;
    assert!(matches!(
        store.entries(actor, last_page).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(store.draft(actor, v.draft_id).await?.selected, 99_998);
    let mut window = page(latest, id);
    window.after = 99_998;
    let read = Instant::now();
    let tail = store.entries(actor, window).await?;
    eprintln!(
        "isolated store 100000 candidates: staged {stored:?}, compared {compared:?}, selected {applied:?}, tail {:?}",
        read.elapsed()
    );
    assert_eq!(
        tail.entries,
        [
            (99_999, candidate(99_999), Some(named)),
            (100_000, candidate(100_000), None)
        ]
    );
    assert!(tail.more_after.is_none());
    let cleared = store
        .edit(
            actor,
            latest,
            Edit::Select(SelectionChange {
                source_id: id,
                range: Range::Rows {
                    ordinals: vec![512, 513, 99_999],
                },
                selection: None,
            }),
        )
        .await?;
    assert_eq!(store.draft(actor, v.draft_id).await?.selected, 99_995);
    let mut edge = page(cleared, id);
    edge.after = 510;
    edge.filter.selected_only = true;
    let kept = store.entries(actor, edge).await?;
    assert_eq!(
        kept.entries.iter().map(|(n, _, _)| *n).collect::<Vec<_>>(),
        [511, 514]
    );
    assert_eq!(kept.more_after, Some(514));
    assert!(count(&db, "SELECT count(*) FROM commissioning_intent").await? <= 196);
    // A mixed filter retains its own arguments across a 4096-row boundary.
    // Verify the exact ids rather than a count that another partition could match.
    let view = store
        .inventory(
            actor,
            Inventory {
                version: cleared,
                source_id: id,
                device_ref: "station".into(),
            },
            budget.clone(),
        )
        .await?;
    let intersection = CandidateFilter {
        inventory_id: Some(view.inventory_id),
        disposition: Some(Disposition::New),
        parent: Some("4660".into()),
        search: Some("LOCAL_409".into()),
        purpose: Some(EntryKind::Point),
        selected_only: true,
    };
    let mut crossed = page(cleared, id);
    crossed.filter = intersection.clone();
    crossed.after = 4094;
    let first = store.entries(actor, crossed.clone()).await?;
    assert_eq!(
        first.entries.iter().map(|row| row.0).collect::<Vec<_>>(),
        [4095, 4096]
    );
    crossed.after = first.more_after.ok_or("missing continuation")?;
    let second = store.entries(actor, crossed.clone()).await?;
    assert_eq!(
        second.entries.iter().map(|row| row.0).collect::<Vec<_>>(),
        [4097, 4098]
    );
    for none in [
        CandidateFilter {
            parent: Some("different".into()),
            ..intersection.clone()
        },
        CandidateFilter {
            search: Some("%_".into()),
            ..intersection.clone()
        },
        CandidateFilter {
            purpose: Some(EntryKind::Action),
            ..intersection.clone()
        },
        CandidateFilter {
            disposition: Some(Disposition::Site),
            ..intersection.clone()
        },
    ] {
        crossed.filter = none.clone();
        let empty = store.entries(actor, crossed.clone()).await?;
        assert!(empty.entries.is_empty() && empty.more_after.is_none());
        assert!(matches!(
            store
                .edit(
                    actor,
                    cleared,
                    Edit::Select(SelectionChange {
                        source_id: id,
                        range: Range::Matching {
                            filter: none,
                            except: vec![4096, 4097]
                        },
                        selection: None,
                    })
                )
                .await,
            Err(NGError::ConfigurationConflict(_))
        ));
    }
    let narrowed = store
        .edit(
            actor,
            cleared,
            Edit::Select(SelectionChange {
                source_id: id,
                range: Range::Matching {
                    filter: intersection,
                    except: vec![4096, 4097, 40999],
                },
                selection: None,
            }),
        )
        .await?;
    let mut verify = page(narrowed, id);
    verify.count = 128;
    verify.bytes = 256 * 1024;
    verify.filter.search = Some("local_409".into());
    let exact = store.entries(actor, verify).await?;
    assert!(exact.more_after.is_none());
    assert_eq!(exact.entries.len(), 111);
    assert_eq!(
        exact
            .entries
            .into_iter()
            .filter_map(|(n, _, choice)| choice.map(|_| n))
            .collect::<Vec<_>>(),
        [4096, 4097, 40999]
    );
    assert_eq!(budget.used_bytes(), empty);
    drop(store);
    db.close().await?;
    repo.close().await?;
    Ok(())
}

#[tokio::test]
async fn recovery_reclaims_unsealed_data_in_pages_and_preserves_sealed_sources(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let (repo, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let actor = account(&db, 54).await?;
    let store = repo.commissioning_store(Arc::new(CommissioningSettings::default()));
    let mut version = store.create(actor, start()).await?;
    let sealed = Uuid::new_v4();
    let orphan = Uuid::new_v4();
    for (id, n) in [(sealed, 1), (orphan, 600)] {
        store.edit(actor, version, source(id, n)).await?;
        store
            .edit(
                actor,
                version,
                Edit::Append {
                    source_id: id,
                    after: 0,
                    rows: (1..=u32::try_from(n)?).map(candidate).collect(),
                },
            )
            .await?;
        if id == sealed {
            version = store.edit(actor, version, Edit::Seal(id)).await?;
        }
    }
    assert!(!store.reclaim(false).await?);
    assert!(store.reclaim(true).await?);
    let left = count(&db, "SELECT count(*) FROM commissioning_candidate").await?;
    assert!((2..601).contains(&left));
    assert!(store
        .edit(actor, version, Edit::Seal(orphan))
        .await
        .is_err());
    // A valid suffix cannot undo a committed first retirement page. Subsequent
    // maintenance must be able to finish even without another process restart.
    let after = u32::try_from(left - 1)?;
    assert!(store
        .edit(
            actor,
            version,
            Edit::Append {
                source_id: orphan,
                after,
                rows: (after + 1..=600).map(candidate).collect()
            }
        )
        .await
        .is_err());
    assert_eq!(count(&db,"SELECT count(*) FROM commissioning_source AS s WHERE
        charged_bytes<>length(CAST(label AS BLOB))+length(CAST(scope AS BLOB))+256+
            (SELECT coalesce(sum(charge),0) FROM commissioning_candidate AS c WHERE c.source_id=s.source_id)").await?,0);
    while store.reclaim(false).await? {}
    assert_eq!(store.sources(actor, version).await?.len(), 1);
    assert_eq!(
        store.entries(actor, page(version, sealed)).await?.entries[0].1,
        candidate(1)
    );
    store.edit(actor, version, Edit::Close).await?;
    while store.reclaim(false).await? {}
    assert_eq!(
        count(&db, "SELECT count(*) FROM commissioning_candidate").await?,
        0
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM commissioning_draft").await?,
        0
    );
    drop(store);
    db.close().await?;
    repo.close().await?;
    Ok(())
}

#[tokio::test]
async fn expired_draft_cannot_be_revived_by_an_already_queued_writer() -> Result<(), Box<dyn Error>>
{
    let installed = InstalledSqlite::new().await?;
    let (repo, db) = InstalledSqlite::open_at_with_pool(installed.path()).await?;
    let actor = account(&db, 58).await?;
    let other = account(&db, 59).await?;
    let actor = Authority {
        policy_revision: other.policy_revision,
        ..actor
    };
    let store = repo.commissioning_store(Arc::new(CommissioningSettings::default()));
    let input = start();
    let version = store.create(actor, input.clone()).await?;
    let other_version = store.create(other, start()).await?;
    let list = || List::Editable { before: None };
    assert_eq!(store.drafts(actor, list()).await?.items[0].version, version);
    assert_eq!(
        store.drafts(other, list()).await?.items[0].version,
        other_version
    );
    assert!(store.draft(other, version.draft_id).await.is_err());
    let id = version.draft_id.to_string();
    let expiry = Utc::now().timestamp_millis() + 320;
    db.execute_raw(raw_sql!(
        Sqlite,
        "UPDATE commissioning_draft SET expires_ms={expiry} WHERE draft_id={id}"
    ))
    .await?;
    assert_eq!(
        store.draft(actor, version.draft_id).await?.expires_ms,
        expiry
    );
    // The fixture owns a separate physical connection. The product cannot
    // obtain BEGIN IMMEDIATE until this transaction releases the write lock.
    let lock = db.begin().await?;
    lock.execute_raw(raw_sql!(
        Sqlite,
        "UPDATE commissioning_draft SET target=target WHERE draft_id={id}"
    ))
    .await?;
    {
        let queued = store.edit(actor, version, Edit::Target(input.target.clone()));
        tokio::pin!(queued);
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut queued)
            .await
            .is_err());
        let left = expiry - Utc::now().timestamp_millis();
        assert!(left > 0);
        tokio::time::sleep(Duration::from_millis(u64::try_from(left)? + 5)).await;
        lock.commit().await?;
        assert!(matches!(
            queued.await,
            Err(NGError::Engineering(EngineeringError::NotFound(_)))
                | Err(NGError::ConfigurationConflict(_))
        ));
    }
    assert!(store.create(actor, input).await.is_err());
    assert!(store.draft(actor, version.draft_id).await.is_err());
    assert!(store.drafts(actor, list()).await?.items.is_empty());
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM commissioning_draft WHERE owner=58 AND revision=1"
        )
        .await?,
        1
    );
    while store.reclaim(false).await? {}
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM commissioning_draft WHERE owner=58"
        )
        .await?,
        0
    );
    assert_eq!(
        store.draft(other, other_version.draft_id).await?.version,
        other_version
    );
    drop(store);
    db.close().await?;
    repo.close().await?;
    Ok(())
}

async fn published_window_fixture(
    db: &DatabaseConnection,
    draft: DraftVersion,
    source: Uuid,
    change: Uuid,
) -> Result<(), Box<dyn Error>> {
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata)
         VALUES(1,'fixture','iec104',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        [SDK_BOOT_CONTRACT.into(),SDK_VERSION.into(),"a".repeat(64).into()]
    )).await?;
    db.execute_unprepared(r#"
        INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture','{}','{}');
        INSERT INTO channel_configuration(channel_id,desired_revision,applied_revision,state) VALUES(1,1,1,'active');
        INSERT INTO channel_revision(channel_id,revision,topology_digest,content_digest,content,content_bytes,created_ms)
            VALUES(1,1,zeroblob(32),zeroblob(32),x'01',1,100);
        INSERT INTO activation_attempt(channel_id,revision,attempt,boot_id,phase,started_ms,finished_ms)
            VALUES(1,1,1,'00000000-0000-4000-8000-000000000009','active',120,130);
    "#).await?;
    let id = draft.draft_id.to_string();
    let revision = draft.revision;
    let change = change.to_string();
    let source = source.to_string();
    db.execute_raw(raw_sql!(Sqlite,r#"
        INSERT INTO configuration_change(change_id,owner,draft_id,draft_revision,preview_id,preview_digest,intent_digest,committed_ms)
        VALUES({change},57,{id},{revision},{id},zeroblob(32),zeroblob(32),110)
    "#)).await?;
    db.execute_raw(raw_sql!(
        Sqlite,
        r#"
        INSERT INTO configuration_change_channel(change_id,channel_id,desired,applications,strategy)
        VALUES({change},1,1,'[[7,1]]','start')
    "#
    ))
    .await?;
    db.execute_raw(raw_sql!(Sqlite,r#"
        INSERT INTO configuration_member(change_id,revision,channel_id,device_id,kind,target_id,source_id,ordinal,business_key,rebind,collect)
        SELECT {change},1,1,5,'point',ordinal,source_id,ordinal,'signal_'||ordinal,0,1
          FROM commissioning_candidate WHERE source_id={source}
    "#)).await?;
    db.execute_raw(raw_sql!(
        Sqlite,
        "UPDATE commissioning_draft SET state='published' WHERE draft_id={id}"
    ))
    .await?;
    Ok(())
}

fn production_fact(point: i32) -> Result<Fact, Box<dyn Error>> {
    let at = Utc::now();
    let key = format!("signal_{point}");
    let sample = PointSample::observed(
        point,
        key.into(),
        NGValue::String(Arc::from("engineering-sample".repeat(64))),
        at,
    );
    let raw = serde_json::to_string_pretty(&json!({
        "device_id":5,"activation":"1","point_key":{"slot":point,"generation":1},"ordinal":point,
        "version":"1","observation":"1","semantic":"1","committed_ms":at.timestamp_millis(),"sample":sample
    }))?;
    Ok(Fact {
        point_id: point,
        app_id: 0,
        field: String::new(),
        kind: EvidenceKind::First,
        sample_key: format!("1/{point}/1/1/1"),
        qualified: true,
        fact: RawValue::from_string(raw)?,
        observed_ms: at.timestamp_millis(),
    })
}

async fn verification_charge(db: &DatabaseConnection) -> Result<i64, Box<dyn Error>> {
    let ledger = count(db, "SELECT used FROM verification_storage WHERE owner=1").await?;
    let windows = count(db, "SELECT sum(retained_bytes) FROM verification_run").await?;
    let independent=count(db,"
        SELECT sum(length(CAST(scope AS BLOB))+1024) + (
            SELECT coalesce(sum(length(fact)+length(CAST(field AS BLOB))+length(CAST(sample_key AS BLOB))+256),0)
              FROM verification_evidence) FROM verification_run").await?;
    assert_eq!(ledger, windows);
    assert_eq!(ledger, independent);
    Ok(ledger)
}

#[tokio::test]
async fn page_lookahead_never_charges_missing_members_or_displaces_an_admitted_delivery(
) -> Result<(), Box<dyn Error>> {
    let fixture = InstalledSqlite::new().await?;
    let (repo, db) = InstalledSqlite::open_at_with_pool(fixture.path()).await?;
    let actor = account(&db, 57).await?;
    let store = repo.commissioning_store(Arc::new(CommissioningSettings::default()));
    let draft = store.create(actor, start()).await?;
    let source_id = Uuid::new_v4();
    store.edit(actor, draft, source(source_id, 4)).await?;
    store
        .edit(
            actor,
            draft,
            Edit::Append {
                source_id,
                after: 0,
                rows: (1..=4).map(candidate).collect(),
            },
        )
        .await?;
    let sealed = store.edit(actor, draft, Edit::Seal(source_id)).await?;
    let change = Uuid::new_v4();
    published_window_fixture(&db, sealed, source_id, change).await?;
    let query = Recheck {
        change_id: change.try_into()?,
        channel_id: 1,
        revision: 1_i64.try_into()?,
        scope: Scope::default(),
    };
    let run = store
        .begin_window(
            Start::Recheck(actor, query),
            ByteBudget::try_new(8 * 1024 * 1024)?,
        )
        .await?
        .ok_or("empty population")?
        .id;
    let mut facts = (1..=4)
        .map(production_fact)
        .collect::<Result<Vec<_>, _>>()?;
    for i in 0..4 {
        let sample = serde_json::from_str::<serde_json::Value>(facts[i].fact.get())?;
        let item = &facts[i];
        let body = json!({
            "application_revision":"1","boundary":"not_applicable","delivery_id":Uuid::new_v4(),
            "app_instance":"1","session":"1","route":"1","repair":"1",
            "observation":"1","version":"1","semantic":"1",
            "sample_key":item.sample_key,"sample":sample["sample"],
            "output":{"state":"filtered"},"customer":"unverified"
        });
        facts.push(Fact {
            point_id: item.point_id,
            app_id: 7,
            field: "filtered".into(),
            kind: EvidenceKind::Delivery,
            sample_key: item.sample_key.clone(),
            qualified: false,
            fact: RawValue::from_string(body.to_string())?,
            observed_ms: item.observed_ms,
        });
    }
    store.record(run, &facts).await?;
    store.seal(run, 0, false).await?;
    let charge = verification_charge(&db).await?;
    for archived in [false, true] {
        if archived {
            while store.reclaim(false).await? {}
            assert!(verification_charge(&db).await? < charge);
        }
        for rows in [1, 4] {
            for app in [Some(7), None] {
                let mut after = 0;
                for index in 0..4 {
                    let input = &facts[index];
                    let delivery = &facts[4 + index];
                    let query = VerifyQuery {
                        run_id: run,
                        app_id: app,
                        point_id: None,
                        after,
                        limit: rows,
                    };
                    // Exact room for this point, its complete delivery and the fixed scope.
                    let budget = 2048
                        + 12
                        + 512
                        + format!("signal_{}", input.point_id).len() * 6
                        + input.fact.get().len()
                        + 256
                        + delivery.field.len() * 6
                        + delivery.fact.get().len()
                        + delivery.sample_key.len();
                    let page = store.verification(actor, query.clone(), budget).await?;
                    assert_eq!(page.rows.len(), 1);
                    let entry = &page.rows[0];
                    assert!(!entry.more_outputs);
                    assert_eq!(entry.point_id, input.point_id);
                    assert_eq!(
                        entry.first.as_ref().ok_or("missing sample")?.get(),
                        input.fact.get()
                    );
                    assert_eq!(entry.outputs.len(), 1);
                    assert_eq!(entry.outputs[0].original.get(), delivery.fact.get());
                    assert_eq!(page.next, (index < 3).then_some(input.point_id));
                    if rows > 1 && index == 0 {
                        // A second sample fits on its own, but the earlier point's evidence takes priority.
                        let base = 2048 + 12 + 2 * (512 + "signal_1".len() * 6);
                        let two_samples =
                            base + facts[0].fact.get().len() + facts[1].fact.get().len();
                        let prefix = store
                            .verification(actor, query.clone(), two_samples.max(budget))
                            .await?;
                        assert_eq!(prefix.rows.len(), 1);
                        assert_eq!(prefix.next, Some(1));
                        assert_eq!(prefix.rows[0].outputs.len(), 1);
                        assert!(!prefix.rows[0].more_outputs);
                    }
                    let smaller = store.verification(actor, query, budget - 1).await;
                    if app.is_some() {
                        assert!(matches!(
                            smaller,
                            Err(NGError::Engineering(EngineeringError::Capacity(
                                "output exceeds verification response budget"
                            )))
                        ));
                    } else {
                        let trimmed = smaller?;
                        assert_eq!(trimmed.rows.len(), 1);
                        assert!(trimmed.rows[0].more_outputs);
                        assert!(trimmed.rows[0].outputs.is_empty());
                    }
                    after = entry.point_id;
                }
            }
        }
    }
    drop(store);
    db.close().await?;
    repo.close().await?;
    Ok(())
}

#[tokio::test]
async fn sealed_evidence_reclaims_storage_preserves_originals_and_rolls_back_interrupted_pages(
) -> Result<(), Box<dyn Error>> {
    let fixture = InstalledSqlite::new().await?;
    let (repo, db) = InstalledSqlite::open_at_with_pool(fixture.path()).await?;
    let actor = account(&db, 57).await?;
    let facts = (1..=130)
        .map(production_fact)
        .collect::<Result<Vec<_>, _>>()?;
    let expected = facts
        .iter()
        .map(|f| f.fact.get().len() + f.sample_key.len() + 256)
        .sum::<usize>();
    let settings = Arc::new(CommissioningSettings {
        max_evidence_bytes: expected + 8192,
        ..Default::default()
    });
    let store = repo.commissioning_store(Arc::clone(&settings));
    let v = store.create(actor, start()).await?;
    let source_id = Uuid::new_v4();
    store.edit(actor, v, source(source_id, 130)).await?;
    store
        .edit(
            actor,
            v,
            Edit::Append {
                source_id,
                after: 0,
                rows: (1..=130).map(candidate).collect(),
            },
        )
        .await?;
    let v = store.edit(actor, v, Edit::Seal(source_id)).await?;
    let change_id = Uuid::new_v4();
    published_window_fixture(&db, v, source_id, change_id).await?;
    let change_id = change_id.try_into()?;
    let revision = 1_i64.try_into()?;
    let budget = ByteBudget::try_new(8 * 1024 * 1024)?;
    let open = |points| {
        Start::Recheck(
            actor,
            Recheck {
                change_id,
                channel_id: 1,
                revision,
                scope: Scope {
                    points,
                    applications: vec![],
                },
            },
        )
    };
    let run = store
        .begin_window(open(vec![]), budget.clone())
        .await?
        .ok_or("no original window")?
        .id;
    let query = |after| VerifyQuery {
        run_id: run,
        after,
        point_id: None,
        app_id: None,
        limit: 64,
    };
    let initial = verification_charge(&db).await?;
    assert!(store.record(run, &[production_fact(131)?]).await.is_err());
    assert_eq!(verification_charge(&db).await?, initial);
    for chunk in facts.chunks(64) {
        store.record(run, chunk).await?;
    }
    let preview = store.verification(actor, query(0), 262144).await?;
    assert_eq!(preview.summary.state, VerificationState::Active);
    assert_eq!(preview.rows.len(), 64);
    assert_eq!(preview.next, Some(64));
    assert_eq!(
        preview.rows[0]
            .first
            .as_ref()
            .ok_or("missing raw sample")?
            .get(),
        facts[0].fact.get()
    );
    assert!(!store.reclaim(false).await?);
    let hot = verification_charge(&db).await?;
    assert_eq!(hot, initial + i64::try_from(expected)?);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM verification_evidence WHERE encoding='pending'"
        )
        .await?,
        130
    );
    assert!(db
        .execute_unprepared("UPDATE verification_evidence SET encoding='literal' WHERE seq=1")
        .await
        .is_err());
    store.seal(run, 0, false).await?;
    // A downstream acknowledgement, an operator check and a closed production
    // window are independent. A closed window does not accept new samples.
    assert!(store.record(run, &[production_fact(1)?]).await.is_err());
    assert_eq!(verification_charge(&db).await?, hot);
    assert!(store.reclaim(false).await?);
    let partial = verification_charge(&db).await?;
    assert!(partial < hot);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM verification_evidence WHERE encoding='pending'"
        )
        .await?,
        2
    );
    db.execute_unprepared(
        "
        CREATE TRIGGER stop_after_evidence BEFORE UPDATE OF used ON verification_storage
         WHEN NEW.used<OLD.used BEGIN SELECT RAISE(ABORT,'stop after payload and window'); END;
    ",
    )
    .await?;
    assert!(store.reclaim(false).await.is_err());
    assert_eq!(verification_charge(&db).await?, partial);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM verification_evidence WHERE encoding='pending'"
        )
        .await?,
        2
    );
    db.execute_unprepared("DROP TRIGGER stop_after_evidence")
        .await?;
    drop(store);
    db.close().await?;
    repo.close().await?;

    let (repo, db) = InstalledSqlite::open_at_with_pool(fixture.path()).await?;
    let store = repo.commissioning_store(Arc::clone(&settings));
    assert_eq!(verification_charge(&db).await?, partial);
    while store.reclaim(true).await? {}
    assert_eq!(
        count(&db, "SELECT count(*) FROM verification_compaction").await?,
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM verification_evidence WHERE encoding='zstd'"
        )
        .await?,
        130
    );
    let archived = verification_charge(&db).await?;
    eprintln!("130 immutable observations: hot={hot},partial={partial},archived={archived}");
    assert!(archived < partial);
    assert!(db
        .execute_unprepared("UPDATE verification_evidence SET fact=x'01' WHERE seq=1")
        .await
        .is_err());
    assert!(db
        .execute_unprepared("DELETE FROM verification_evidence WHERE seq=1")
        .await
        .is_err());
    let mut after = 0;
    let mut seen = 0;
    loop {
        let page = store.verification(actor, query(after), 24 * 1024).await?;
        assert_eq!(page.summary.state, VerificationState::Complete);
        for item in page.rows {
            assert_eq!(item.point_id, i32::try_from(seen + 1)?);
            assert_eq!(
                item.first
                    .as_ref()
                    .ok_or("missing archived evidence")?
                    .get(),
                facts[seen].fact.get()
            );
            assert!(item.outputs.is_empty());
            seen += 1;
        }
        let Some(next) = page.next else {
            break;
        };
        assert!(next > after);
        after = next;
    }
    assert_eq!(seen, facts.len());
    let again = store
        .begin_window(open((1..=128).collect()), budget.clone())
        .await?
        .ok_or("no later window")?
        .id;
    assert_ne!(again, run);
    store.record(again, &facts[..64]).await?;
    let in_use = verification_charge(&db).await?;
    assert!(matches!(
        store.record(again, &facts[64..128]).await,
        Err(NGError::Engineering(EngineeringError::Capacity(
            "verification storage"
        )))
    ));
    assert_eq!(verification_charge(&db).await?, in_use);
    let mut narrowed = query(0);
    narrowed.run_id = again;
    narrowed.app_id = Some(7);
    narrowed.point_id = Some(127);
    store.checkpoint_gaps(again, 16).await?;
    store.checkpoint_gaps(again, 16).await?;
    assert!(matches!(
        store.checkpoint_gaps(again, 15).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        store.seal(again, 0, false).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert_eq!(verification_charge(&db).await?, in_use);
    let missing = store.verification(actor, narrowed, 262144).await?;
    assert_eq!(missing.summary.state, VerificationState::Active);
    assert_eq!(missing.summary.gaps, 16);
    assert_eq!(missing.summary.predecessor, Some(run));
    assert_eq!(missing.summary.qualified, 64);
    assert_eq!(missing.rows.len(), 1);
    assert_eq!(missing.rows[0].point_id, 127);
    assert!(missing.rows[0].first.is_none());
    store.seal(again, 64, false).await?;
    assert!(matches!(
        store.checkpoint_gaps(again, 65).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    let mut sealed_query = query(0);
    sealed_query.run_id = again;
    let sealed = store.verification(actor, sealed_query, 262144).await?;
    assert_eq!(sealed.summary.state, VerificationState::Partial);
    assert_eq!(sealed.summary.gaps, 64);
    while store.reclaim(false).await? {}
    assert_eq!(
        store
            .verification(actor, query(129), 262144)
            .await?
            .summary
            .qualified,
        130
    );
    verification_charge(&db).await?;
    drop(store);
    db.close().await?;
    repo.close().await?;
    Ok(())
}
