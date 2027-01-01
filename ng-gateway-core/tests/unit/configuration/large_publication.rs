//! File-backed end-to-end commissioning through the actual draft, review,
//! projection, writer, history and activation owners. Transport is isolated
//! by the existing fixture factory; independent network tests are separate.

use super::*;
use futures::{future, TryStreamExt};
use ng_gateway_domain::{
    domain::{
        commissioning::{
            candidate::{CandidateFilter, Intent, Range, Selection, SelectionChange},
            publication::IntentDigest,
            Device, Edit, Source, Target,
        },
        control::feedback::{Expected, Rule},
    },
    json_copy,
    settings::SqliteWriterSettings,
};
use ng_gateway_models::{
    commissioning::{Coverage, Entry, EntryKind, Protocol, SourceKind},
    identity::OperationId,
    sample::FeedbackBasis,
};
use sea_orm::{sqlx::sqlite::SqliteOperation, StreamTrait};
use std::sync::{mpsc, OnceLock};
use tokio::sync::{oneshot, Semaphore};

fn signal(ioa: u32) -> Entry {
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
        configuration: serde_json::json!({"typeId":1,"ioa":ioa}),
        sample: None,
        unavailable: None,
    }
}

fn selection() -> Selection {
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
        applications: Vec::new(),
    }
}

async fn scalar(db: &DatabaseConnection, sql: &str) -> Result<i64, Box<dyn StdError>> {
    Ok(db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            sql.to_owned(),
        ))
        .await?
        .ok_or("missing aggregate")?
        .try_get_by_index(0)?)
}

async fn admit_results(
    f: &Fixture,
    authority: PhysicalAuthorityId,
    device: i32,
) -> Result<Vec<OperationId>, Box<dyn StdError>> {
    let mut ids = vec![];
    for item in 0..12 {
        let id = OperationId::try_from(Uuid::new_v4())?;
        let input = ControlRegistration {
            broker: None,
            session: None,
            operation_id: id,
            principal: "app:1".into(),
            scope: "fixture".into(),
            idempotency_key: format!("independent-{item}").parse()?,
            client_request: sqlite::intent(&serde_json::json!({"write":true})),
            target_snapshot: sqlite::resolution(1, device, "independent-control"),
            channel_id: 1i32.try_into().expect("valid fixture channel_id"),
            device_id: device.try_into()?,
            authority_binding_revision: 2u64
                .try_into()
                .expect("valid fixture authority_binding_revision"),
            binding: ControlBinding {
                authority_id: authority,
                requires_termination: false,
                requires_release: false,
                footprints: vec![ControlFootprint::Object {
                    space: "qualification".into(),
                    key: item.to_string(),
                }],
            },
            configuration_revision: f.state(1).await?.desired_revision_value()?.try_into()?,
            deadline: Utc::now() + ChronoDuration::seconds(120),
        };
        f.operations
            .register(
                sqlite::control_registration(&input, &f.receiving)?,
                &f.coordinator.control_capacity,
                &f.receiving,
            )
            .await?;
        f.operations
            .record_dispatch(
                id,
                ControlOperationState::Registered,
                None,
                ControlSendPhase::Operate,
                Dispatch::default(),
                &f.receiving,
            )
            .await?;
        ids.push(id);
    }
    Ok(ids)
}

/// Hash the actual original inputs and grants on a separate connection.
/// Use only fixed table names and stream the selected bytes in key order.
async fn publication_state(db: &DatabaseConnection) -> Result<[u8; 32], Box<dyn StdError>> {
    let mut digest = Sha256::new();
    for sql in [
        "SELECT json_array(id,name,driver_config) FROM channel ORDER BY id",
        "SELECT json_array(channel_id,desired_revision,applied_revision,state) FROM channel_configuration ORDER BY channel_id",
        "SELECT json_array(id,channel_id,device_name,driver_config) FROM device ORDER BY id",
        "SELECT json_array(id,device_id,key,name,driver_config) FROM point ORDER BY id",
        "SELECT json_array(device_id,target_kind,target_id,application_id,app_revision,revision,hex(binding_digest)) FROM control_exposure ORDER BY device_id,target_kind,target_id,application_id",
        "SELECT json_array(device_id,target_kind,target_id,point_id,condition,stale) FROM feedback_definition ORDER BY device_id,target_kind,target_id,point_id",
        "SELECT json_array(source_id,draft_id,entries,hex(digest),sealed,scope) FROM commissioning_source ORDER BY source_id",
        "SELECT json_array(source_id,ordinal,descriptor) FROM commissioning_candidate ORDER BY source_id,ordinal",
        "SELECT json_array(preview_id,category,start,items,hex(digest),body) FROM commissioning_comparison ORDER BY preview_id,category,start",
        "SELECT json_array(preview_id,draft_id,revision,hex(digest),impact) FROM commissioning_preview ORDER BY preview_id",
        "SELECT hex(receipt) FROM gateway_writer_witness WHERE singleton=1",
    ] {
        digest.update(sql);
        let mut rows=db.stream_raw(Statement::from_string(DatabaseBackend::Sqlite,sql)).await?;
        while let Some(row)=rows.try_next().await? {
            let value=row.try_get_by_index::<String>(0)?;
            digest.update(value.len().to_le_bytes());
            digest.update(value.as_bytes());
        }
    }
    Ok(digest.finalize().into())
}

/// The trigger aborts a particular real point insertion. A rejection during
/// review, admission or an earlier SQL statement is not a rollback witness.
async fn refuse_insert(
    db: &DatabaseConnection,
    writer: &DatabaseConnection,
    c: &Arc<ConfigurationCoordinator>,
    approved: Approved,
    ordinal: u32,
) -> Result<(), Box<dyn StdError>> {
    let channel = approved.candidate.topology.channel.channel_id;
    let input = request_input_fixture::input(&c.original, || approved)?;
    let inserted = Arc::new(AtomicUsize::new(0));
    let aborted = Arc::new(AtomicUsize::new(0));
    // The private database owns the fault across physical writer replacements.
    db.execute_unprepared(&format!(
        "CREATE TRIGGER main.refuse_reviewed_point AFTER INSERT ON point WHEN new.id={ordinal}
         BEGIN SELECT RAISE(ABORT,'refused a reviewed point'); END"
    ))
    .await?;
    let pool = writer.get_sqlite_connection_pool();
    pool.acquire().await?.close().await?;
    {
        let mut conn = pool.acquire().await?;
        let mut handle = conn.lock_handle().await?;
        let inserts = Arc::clone(&inserted);
        handle.set_update_hook(move |event| {
            if event.database == "main"
                && event.table == "point"
                && event.operation == SqliteOperation::Insert
            {
                inserts.fetch_add(1, Ordering::Release);
            }
        });
        let rollbacks = Arc::clone(&aborted);
        handle.set_rollback_hook(move || {
            rollbacks.fetch_add(1, Ordering::Release);
        });
    }
    let rejected = c.commission(input).await.into_parts().value;
    {
        let mut conn = pool.acquire().await?;
        let mut handle = conn.lock_handle().await?;
        handle.remove_update_hook();
        handle.remove_rollback_hook();
    }
    db.execute_unprepared("DROP TRIGGER main.refuse_reviewed_point")
        .await?;
    let Err(NGError::StorageError(StorageError::DBError(failure))) = rejected else {
        return Err(format!(
            "did not reach reviewed point {ordinal}: {:?}",
            rejected.err()
        )
        .into());
    };
    assert!(
        failure.to_string().contains("refused a reviewed point"),
        "{failure}"
    );
    assert_eq!(inserted.load(Ordering::Acquire), usize::try_from(ordinal)?);
    assert_eq!(aborted.load(Ordering::Acquire), 1);
    assert!(c.runtime.get_channel(channel).is_none());
    Ok(())
}

async fn qualify(size: u32) -> Result<(), Box<dyn StdError>> {
    let directory = TempDir::new()?;
    let large = size >= 100_000;
    let mut database = Sqlite {
        path: directory.path().join("publication.db"),
        ..Sqlite::default()
    };
    if large {
        // A separate installation profile for the declared 100k-point workload.
        // Do not alter the ordinary installation limit or the control timeout.
        database.writer = SqliteWriterSettings {
            max_bytes: 512 * 1024 * 1024,
            max_work: 4_194_304,
            ..Default::default()
        };
    }
    let (repo, pools) = InstalledSqlite::observe_fresh_pools(
        &database,
        ByteBudget::try_new(if large {
            1024 * 1024 * 1024
        } else {
            64 * 1024 * 1024
        })?,
    )
    .await?;
    let writer = pools.writer;
    drop(pools.reader);
    let db = InstalledSqlite::fixture_connection(&database).await?;
    let fixture = Fixture::with_repository(
        Southward::default(),
        &repo,
        db.clone(),
        (&EngineeringSettings::default()).into(),
        None,
    )
    .await?;
    let f = &fixture;
    let c = &f.coordinator;
    let authority = physical_authority(f).await?;
    let device = bind_device(f, 1, authority).await?;
    f.controls.engineering.store(true, Ordering::Release);
    for sql in [
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata)
        SELECT 2,'fixture-104','iec104',source,version,boot_contract,sdk_version,os_type,os_arch,size,'/fixture/iec104','cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',metadata FROM driver WHERE id=1",
        "INSERT INTO plugin(id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata) VALUES(1,'recipient','recipient','1.0.0','boot','0.0.0-boot',0,'builtin://test','','{}')",
        "INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy) VALUES(1,1,'test','{}','{}','{}')",
        "INSERT INTO app_sub(app_id,all_devices) VALUES(1,1)",
    ] {db.execute_unprepared(sql).await?;}
    let installation = repo
        .driver_artifacts()
        .driver_installation(2, &f.receiving)
        .await?
        .ok_or("fixture driver absent")?;
    c.runtime.southward_registry.insert(
        2,
        SouthwardRegistration::fixture(
            Shared::try_new(&c.runtime.allocation_budget, || TestFactory {
                controls: Arc::clone(&f.controls),
            })?
            .map(|model| model as &dyn DriverFactory),
            (*installation.identity).clone(),
        ),
    );
    let mut publication_channel = new_channel(
        "publication",
        serde_json::json!({"host":"127.0.0.1","port":2404}),
    );
    publication_channel.driver_id = 2;
    let mut actor = f.editor.authority;
    actor.deadline = Some(Instant::now() + Duration::from_secs(300));
    let store = &c.commissioning;
    let version = store
        .create(
            actor,
            NewDraft {
                restore: None,
                request_id: Uuid::new_v4(),
                protocol: Protocol::Iec104,
                channel_id: None,
                device_id: None,
                target: Target {
                    restoration: None,
                    channel: Some(publication_channel),
                    devices: vec![Device {
                        local_ref: "station".into(),
                        device_id: None,
                        name: "RTU".into(),
                        device_type: "station".into(),
                        driver_config: Some(serde_json::json!({"ca":4660})),
                    }],
                },
            },
        )
        .await?;
    let source = Uuid::new_v4();
    store
        .edit(
            actor,
            version,
            Edit::BeginSource(Source {
                retired: 0,
                id: source,
                kind: SourceKind::Observation,
                label: "isolated fixture".into(),
                digest: [0x15; 32],
                asset: None,
                coverage: Coverage {
                    complete: true,
                    ..Default::default()
                },
                entries: size as usize,
                created_ms: Utc::now().timestamp_millis(),
            }),
        )
        .await?;
    for after in (0..size).step_by(1000) {
        let entries = (after + 1..=(after + 1000).min(size)).map(signal).collect();
        store
            .edit(
                actor,
                version,
                Edit::Append {
                    source_id: source,
                    after,
                    rows: entries,
                },
            )
            .await?;
    }
    let mut version = store.edit(actor, version, Edit::Seal(source)).await?;
    version = store
        .edit(
            actor,
            version,
            Edit::Select(SelectionChange {
                source_id: source,
                range: Range::Matching {
                    filter: CandidateFilter::default(),
                    except: vec![],
                },
                selection: Some(selection()),
            }),
        )
        .await?;
    // Confirm the actual write and feedback footprint one row at a time.
    let writable = 12;
    for ordinal in 1..=writable {
        let mut choice = selection();
        choice.access = Some(StoredAccessMode::ReadWrite);
        choice.write_binding =
            Some(serde_json::json!({"ioa":ordinal+500_000,"typeId":45,"controlMode":"direct"}));
        choice.applications = vec![1];
        choice.feedback = vec![Rule {
            point_key: format!("signal_{ordinal}"),
            expected: Expected::Written,
            basis: FeedbackBasis::SourceGood,
            tolerance: None,
            require_change: true,
            stable_ms: 0,
            timeout_ms: 10_000,
        }];
        version = store
            .edit(
                actor,
                version,
                Edit::Select(SelectionChange {
                    source_id: source,
                    range: Range::Rows {
                        ordinals: vec![ordinal],
                    },
                    selection: Some(choice),
                }),
            )
            .await?;
    }
    let context = c.review_context(actor, version, Uuid::new_v4(), 2, None)?;
    let budget = ByteBudget::try_new(if large {
        1536 * 1024 * 1024
    } else {
        128 * 1024 * 1024
    })?;
    let planned = store.prepare(context.clone(), budget.clone(), None).await?;
    let history = planned.history_bytes;
    let review = c.review(context.clone(), planned).await?;
    assert_eq!(review.impact.conflict_count, 0, "{:?}", review.impact);
    assert_eq!(review.impact.new_points, size);
    let staged = store.stage_review(actor, review.clone(), history).await?;
    assert!(staged.storage.fits());
    let comparison_bytes = scalar(
        &db,
        "SELECT coalesce(sum(length(CAST(body AS BLOB))),0) FROM commissioning_comparison",
    )
    .await?;
    assert!(comparison_bytes > 0, "missing staged comparison");
    let confirmation = Confirmation {
        change_id: Uuid::new_v4().try_into()?,
        version,
        preview_id: review.id,
        preview_digest: review.digest,
        confirmed_reconnect_channels: review.impact.reconnect_channels.clone(),
    };
    let change_id = confirmation.change_id;
    let intent_digest = IntentDigest(Sha256::digest(serde_json::to_vec(&confirmation)?).into());
    let prepare = async || {
        let candidate = store.prepare(context.clone(), budget.clone(), None).await?;
        review.verify_rebuild(&candidate.preview)?;
        Ok::<_, Box<dyn StdError>>(Approved {
            context: context.clone(),
            candidate,
            confirmation: confirmation.clone(),
            intent_digest,
            _draft: Arc::new(()),
            _permit: Arc::new(Semaphore::new(1)).try_acquire_owned()?,
        })
    };
    let original = publication_state(&db).await?;
    for ordinal in [1, size / 2, size] {
        refuse_insert(&db, &writer, c, prepare().await?, ordinal).await?;
        assert_eq!(
            publication_state(&db).await?,
            original,
            "failed publication at {ordinal}"
        );
        assert!(store.receipt(actor, change_id).await?.is_none());
        assert_eq!(
            scalar(
                &db,
                "SELECT count(*) FROM channel_revision WHERE channel_id=2"
            )
            .await?,
            0
        );
    }
    let approved = prepare().await?;
    let channel = approved.candidate.topology.channel.channel_id;
    let ids = admit_results(f, authority, device).await?;
    let input = request_input_fixture::input(&c.original, || approved)?;
    let first = Arc::new(OnceLock::new());
    let wake = Arc::new(Notify::new());
    let switched = (Arc::clone(&first), Arc::clone(&wake));
    let (point, inserted) = oneshot::channel();
    let (resume, queued) = mpsc::sync_channel(1);
    let (resumed, witness) = oneshot::channel();
    {
        let mut connection = writer.get_sqlite_connection_pool().acquire().await?;
        let mut handle = connection.lock_handle().await?;
        let mut rendezvous = Some((point, resumed));
        // At the first real point INSERT, queue both contended readers and
        // prove that an unrelated channel is available before resuming SQL.
        handle.set_update_hook(move |event| {
            if event.database == "main"
                && event.table == "point"
                && event.operation == SqliteOperation::Insert
            {
                if let Some((point, resumed)) = rendezvous.take() {
                    if point.send(()).is_ok()
                        && queued.recv_timeout(Duration::from_secs(10)).is_ok()
                    {
                        let _ = resumed.send(());
                    }
                }
            }
        });
        // Start at the writer proof, before the first point mutation.
        handle.set_progress_handler(100, move || {
            if switched.0.get().is_none() && switched.0.set(Instant::now()).is_ok() {
                switched.1.notify_one();
            }
            true
        });
    }
    let gates = async {
        let index = c.runtime.runtime_index();
        time::timeout(Duration::from_secs(60), inserted).await??;
        let mut publication = pin!(index.publication.lock());
        let mut affected = pin!(index.channel_gate(channel).read_owned());
        assert!(futures::poll!(&mut publication).is_pending());
        assert!(futures::poll!(&mut affected).is_pending());
        drop(index.channel_gate(1).try_read_owned()?);
        resume.send(())?;
        witness.await?;
        drop(publication.await);
        drop(affected.await);
        Ok::<_, Box<dyn StdError>>(())
    };
    let publish = async {
        let result = c.commission(input).await.into_parts().value;
        wake.notify_one();
        result
    };
    let controls = async {
        wake.notified().await;
        let Some(start) = first.get() else {
            return Ok::<_, Box<dyn StdError>>(Vec::new());
        };
        let results = future::join_all(ids.iter().map(|id| async {
            let status = f
                .operations
                .record_transition(
                    *id,
                    ControlOperationState::Dispatching,
                    Some(ControlSendPhase::Operate),
                    ControlTransition {
                        state: ControlOperationState::ProtocolSucceeded,
                        reason: "isolated confirmation".into(),
                        evidence: Some(serde_json::json!({"confirmed":true})),
                    },
                    &f.receiving,
                )
                .await?;
            assert_eq!(status.state, ControlOperationState::ProtocolSucceeded);
            let end = f
                .operations
                .prepare_completion(
                    *id,
                    json_copy::copy_value(
                        &f.receiving,
                        &(serde_json::json!({"outcome":"protocolSucceeded"})),
                    )?,
                    &f.receiving,
                )?
                .persist()
                .await?;
            assert!(end.completion_fingerprint.is_some());
            Ok::<_, Box<dyn StdError>>(start.elapsed())
        }))
        .await;
        results.into_iter().collect::<Result<Vec<_>, _>>()
    };
    let (result, observed, waits) = tokio::join!(publish, controls, gates);
    {
        let mut connection = writer.get_sqlite_connection_pool().acquire().await?;
        let mut handle = connection.lock_handle().await?;
        handle.remove_progress_handler();
        handle.remove_update_hook();
    }
    result?;
    waits?;
    let mut elapsed = observed?;
    assert_eq!(elapsed.len(), ids.len());
    elapsed.sort_unstable();
    let max = elapsed.last().ok_or("no concurrent results")?;
    let deadline = Duration::from_millis(ControlSettings::default().default_timeout_ms);
    let timeouts = elapsed
        .iter()
        .filter(|duration| **duration >= deadline)
        .count();
    assert_eq!(f.state(channel).await?.state, ConfigurationState::Active);
    let receipt = store
        .receipt(actor, change_id)
        .await?
        .ok_or("lost original publication")?;
    assert_eq!(receipt.channels.len(), 1);
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM point").await?,
        i64::from(size)
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM control_exposure").await?,
        i64::from(writable)
    );
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM feedback_definition").await?,
        i64::from(writable)
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT count(*) FROM channel_revision WHERE channel_id=2"
        )
        .await?,
        1
    );
    assert_eq!(scalar(&db,"SELECT count(*) FROM control_operation WHERE state='protocolSucceeded' AND remaining_bytes=0 AND completion_fingerprint IS NOT NULL").await?,12);
    assert_eq!(
        scalar(&db, "SELECT count(*) FROM control_operation_occupancy").await?,
        0
    );
    assert_eq!(
        timeouts, 0,
        "durable results exceeded {deadline:?}, maximum {max:?}"
    );
    c.shutdown().await?;
    db.close().await?;
    repo.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reviewed_draft_enters_real_writer_before_independent_control_results(
) -> Result<(), Box<dyn StdError>> {
    qualify(1_000).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit 100k commissioning installation"]
async fn one_hundred_thousand_point_commissioning_and_control_results(
) -> Result<(), Box<dyn StdError>> {
    qualify(100_000).await
}
