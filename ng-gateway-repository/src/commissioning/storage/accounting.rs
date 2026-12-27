//! A separate file owner independently recomputes durable usage. No online
//! admission is allowed to call this unindexed whole-history audit.
use super::{Activity, Allocation, HistoryCharge, Storage, Transfer};
use ng_gateway_domain::{
    domain::commissioning::publication::PreviewId,
    error::{engineering::EngineeringError, NGError},
};
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{raw_sql, ConnectionTrait, DatabaseTransaction, TransactionTrait};
use std::error::Error;
use uuid::Uuid;

async fn audit(tx: &DatabaseTransaction) -> Result<Storage, Box<dyn Error>> {
    let row=tx.query_one_raw(raw_sql!(Sqlite,r#"
        SELECT
          (SELECT coalesce(sum(256+length(cast(target AS blob))),0)
              FROM commissioning_draft WHERE protocol IS NOT NULL OR state='published') AS drafts,
          (SELECT coalesce(sum(256+length(cast(label AS blob))+length(cast(scope AS blob))),0)
              FROM commissioning_source)
            + (SELECT coalesce(sum(128+length(cast(descriptor AS blob))
                     +length(cast(parent AS blob))*2+length(cast(native_id AS blob))*2
                     +length(cast(label AS blob))),0) FROM commissioning_candidate) AS sources,
          (SELECT coalesce(sum(128+length(cast(proposal AS blob))),0)
              FROM commissioning_iec61850) AS worksheets,
          (SELECT coalesce(sum(128+length(cast(positions AS blob))+length(cast(choices AS blob))),0)
              FROM commissioning_intent) AS selections,
          (SELECT coalesce(sum(192+length(cast(p.impact AS blob))),0)
              FROM commissioning_preview p JOIN commissioning_draft d USING(draft_id)
             WHERE d.protocol IS NOT NULL)
            + (SELECT coalesce(sum(128+length(cast(body AS blob))),0) FROM commissioning_comparison) AS previews,
          (SELECT coalesce(sum(256+length(cast(target AS blob))),0)
              FROM commissioning_draft WHERE protocol IS NULL AND state!='published')
            + (SELECT coalesce(sum(192+length(cast(p.impact AS blob))),0)
                FROM commissioning_preview p JOIN commissioning_draft d USING(draft_id)
               WHERE d.protocol IS NULL)
            + (SELECT coalesce(sum(96+length(command)),0) FROM commissioning_edit) AS edits,
          (SELECT coalesce(sum(160+length(content)),0) FROM channel_revision)
            + (SELECT coalesce(sum(128+length(cast(business_key AS blob))+coalesce(length(source_id),0)),0)
                 FROM configuration_member)
            + 256*(SELECT count(*) FROM configuration_change)
            + (SELECT coalesce(sum(128+length(cast(applications AS blob))),0)
                 FROM configuration_change_channel) AS history,
          (SELECT coalesce(sum(256+length(cast(target AS blob))),0) FROM commissioning_draft WHERE state='published')
            + (SELECT coalesce(sum(charged_bytes),0) FROM commissioning_source JOIN commissioning_draft USING(draft_id)
                 WHERE state='published' AND sealed=1)
            + (SELECT coalesce(sum(128+length(cast(proposal AS blob))),0) FROM commissioning_iec61850
                 JOIN commissioning_draft USING(draft_id) WHERE state='published')
            + (SELECT coalesce(sum(128+length(cast(positions AS blob))+length(cast(choices AS blob))),0)
                 FROM commissioning_intent JOIN commissioning_draft USING(draft_id) WHERE state='published') AS published,
          (SELECT count(*) FROM engineering_asset_usage
            WHERE assets=(SELECT count(*) FROM engineering_asset)
              AND bytes=(SELECT coalesce(sum(size_bytes),0) FROM engineering_asset)) AS valid_assets
    "#)).await?.ok_or("no usage")?;
    assert_eq!(row.try_get::<i64>("", "valid_assets")?, 1);
    let mut expected = Storage {
        drafts: row.try_get("", "drafts")?,
        sources: row.try_get("", "sources")?,
        worksheets: row.try_get("", "worksheets")?,
        selections: row.try_get("", "selections")?,
        previews: row.try_get("", "previews")?,
        edits: row.try_get("", "edits")?,
        history: row.try_get("", "history")?,
        published: row.try_get("", "published")?,
        used: 0,
    };
    expected.used = expected.drafts
        + expected.sources
        + expected.worksheets
        + expected.selections
        + expected.previews
        + expected.edits
        + expected.history;
    assert_eq!(Storage::read(tx).await?, expected);
    Ok(expected)
}

#[tokio::test]
async fn exact_budget_replacement_cascade_and_publication_transfer() -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(installed.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    let tx = db.begin().await?;
    assert_eq!(audit(&tx).await?.used, 0);
    tx.execute_unprepared(r#"
        INSERT INTO engineering_asset(digest,size_bytes,source_json,imported_by,created_at)
          VALUES(printf('%064d',1),121,'{"kind":"scl"}','operator','2026-12-01');
        INSERT INTO commissioning_draft
            (draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
          SELECT printf('%036d',1),installation_id,1,printf('%036d',1),zeroblob(32),'iec61850',1,'editing','{"name":"站"}',1,100 FROM gateway_boot;
        INSERT INTO commissioning_source
            (source_id,draft_id,draft_revision,sealed,kind,label,digest,asset_digest,scope,entries,charged_bytes,complete,gaps,created_ms)
          VALUES(printf('%036d',1),printf('%036d',1),1,1,'scl','站',zeroblob(32),printf('%064d',1),'{}',1,261,1,0,1);
        INSERT INTO commissioning_candidate(source_id,ordinal,parent,native_id,purpose,bulk_read,label,descriptor)
          VALUES(printf('%036d',1),1,'A','123','point',1,'开关','{"name":"开关"}');
        UPDATE commissioning_source SET charged_bytes=charged_bytes+(SELECT charge FROM commissioning_candidate);
        INSERT INTO commissioning_iec61850(draft_id,source_id,intent,binding,proposal)
          VALUES(printf('%036d',1),printf('%036d',1),zeroblob(32),zeroblob(32),'{"name":"站"}');
        INSERT INTO commissioning_intent VALUES(
          printf('%036d',1),printf('%036d',1),0,1,0,'[1]','[{"key":"a"}]');
        INSERT INTO commissioning_preview(preview_id,draft_id,revision,quick,scope_digest,digest,impact,expires_ms)
          VALUES('00000000-0000-4000-8000-000000000001',printf('%036d',1),1,0,zeroblob(32),zeroblob(32),'{}',100);
        INSERT INTO commissioning_comparison VALUES('00000000-0000-4000-8000-000000000001','added',0,1,zeroblob(32),'[{"value":true}]');
    "#).await?;
    let staged = audit(&tx).await?;
    assert!(staged.sources > 261 && staged.previews > 0 && staged.selections > 0);
    let proposal = PreviewId::try_from(Uuid::parse_str("00000000-0000-4000-8000-000000000001")?)?;
    let protected = usize::try_from(staged.used - staged.previews)?;
    let boundary = Storage::forecast(&tx, proposal, 6144 - protected, 8192).await?;
    assert!(boundary.fits());
    assert_eq!(
        (
            boundary.projected,
            boundary.ceiling,
            boundary.remaining(),
            boundary.shortfall()
        ),
        (6144, 6144, 0, 0)
    );
    let above = Storage::forecast(&tx, proposal, 6145 - protected, 8192).await?;
    assert!(!above.fits());
    assert_eq!(above.shortfall(), 1);
    assert_eq!(above.permanent_after, 6145);
    assert_eq!(above.permanent_growth, 6145);
    assert_eq!(audit(&tx).await?, staged);
    tx.execute_unprepared(
        r#"
        INSERT INTO commissioning_iec61850(draft_id,source_id,intent,binding,proposal)
          VALUES(printf('%036d',1),printf('%036d',1),zeroblob(32),zeroblob(32),'{}')
          ON CONFLICT(draft_id) DO UPDATE SET proposal=excluded.proposal;
        DELETE FROM commissioning_preview;
        UPDATE commissioning_intent SET choices='[1]';
    "#,
    )
    .await?;
    let replaced = audit(&tx).await?;
    assert!(replaced.worksheets < staged.worksheets && replaced.selections < staged.selections);
    assert_eq!(replaced.previews, 0);
    assert!(Storage::forecast(&tx, proposal, 0, 8192).await.is_err());
    assert!(tx
        .execute_unprepared("DELETE FROM engineering_asset")
        .await
        .is_err());
    tx.execute_unprepared("SAVEPOINT seal; UPDATE commissioning_draft SET state='published'")
        .await?;
    for statement in [
        "UPDATE commissioning_draft SET target='{}'",
        "UPDATE commissioning_intent SET choices='[2]'",
        "DELETE FROM commissioning_intent",
        "UPDATE commissioning_iec61850 SET proposal='{\"changed\":true}'",
        "DELETE FROM commissioning_iec61850",
        "INSERT INTO commissioning_intent SELECT draft_id,source_id,1,1,0,'[1]',choices FROM commissioning_intent",
    ] {
        assert!(tx.execute_unprepared(statement).await.is_err(),"{statement}");
    }
    let published = audit(&tx).await?;
    assert_eq!(published.used, replaced.used);
    assert_eq!(published.published, published.used);
    assert_eq!(
        super::Allocation::try_from(&published)?.unused(Activity::Onboarding, 8192),
        1024
    );
    assert_eq!(
        super::Allocation::try_from(&published)?.unused(Activity::Editing, 8192),
        1024
    );
    tx.execute_unprepared("ROLLBACK TO seal; RELEASE seal")
        .await?;
    tx.execute_unprepared("DELETE FROM commissioning_draft; DELETE FROM engineering_asset")
        .await?;
    assert_eq!(audit(&tx).await?.used, 0);
    let capacity = 8192usize;
    Storage::reserve_source(&tx, 7168, capacity).await?;
    assert!(matches!(
        Storage::reserve_source(&tx, 7169, capacity).await,
        Err(NGError::Engineering(EngineeringError::Limit {
            resource: "stored_source_bytes",
            requested: 7169,
            maximum: 7168
        }))
    ));
    tx.execute_unprepared(r#"
        INSERT INTO commissioning_draft
            (draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
          SELECT printf('%036d',2),installation_id,2,printf('%036d',2),zeroblob(32),NULL,1,'editing','"point"',1,100 FROM gateway_boot;
        INSERT INTO commissioning_preview(preview_id,draft_id,revision,quick,scope_digest,digest,impact,expires_ms)
          VALUES('00000000-0000-4000-8000-000000000002',printf('%036d',2),1,1,zeroblob(32),zeroblob(32),'{}',100);
        INSERT INTO commissioning_edit VALUES('00000000-0000-4000-8000-000000000002',1,CAST('{"command":"直接编辑"}' AS BLOB),zeroblob(32));
    "#).await?;
    let edit = audit(&tx).await?;
    assert_eq!(edit.edits, edit.used);
    let form = PreviewId::try_from(Uuid::parse_str("00000000-0000-4000-8000-000000000002")?)?;
    let mut charge = HistoryCharge::begin();
    charge.channel(2, "[]")?;
    charge.members(1, "status".len(), Activity::Editing)?;
    let expected = Storage::forecast(&tx, form, charge.bytes(), capacity).await?;
    assert!(expected.fits());
    assert_eq!(expected.editing_reserve, 1024);
    assert_eq!(expected.onboarding_reserve, 1024);
    assert_eq!(audit(&tx).await?, edit);
    tx.execute_unprepared(r#"
        INSERT INTO channel_revision(channel_id,revision,topology_digest,content_digest,content,content_bytes,created_ms)
            VALUES(5,1,zeroblob(32),zeroblob(32),x'0102',2,100);
        INSERT INTO configuration_change SELECT draft_id,2,draft_id,1,'00000000-0000-4000-8000-000000000002',zeroblob(32),zeroblob(32),80 FROM commissioning_draft;
        INSERT INTO configuration_change_channel(change_id,channel_id,desired,applications,strategy)
            SELECT draft_id,5,1,'[]','start' FROM commissioning_draft;
        INSERT INTO configuration_member(change_id,revision,channel_id,device_id,kind,target_id,source_id,ordinal,business_key,rebind,collect)
            SELECT draft_id,1,5,9,'point',7,NULL,NULL,'status',0,1 FROM commissioning_draft;
        DELETE FROM commissioning_preview;
        UPDATE commissioning_draft SET state='published';
    "#).await?;
    Storage::publish(&tx, capacity).await?;
    let final_state = audit(&tx).await?;
    assert_eq!(final_state.edits, 0);
    assert_eq!(expected.projected, u64::try_from(final_state.used)?);
    assert_eq!(
        expected.permanent_growth,
        u64::try_from(final_state.history + final_state.published)?
    );
    assert_eq!(expected.permanent_after, expected.projected);
    assert_eq!(expected.remaining(), 6144 - expected.projected);
    assert!(final_state.history > 0);
    assert!(tx
        .execute_unprepared("DELETE FROM commissioning_draft")
        .await
        .is_err());
    tx.commit().await?;
    let failed = db.begin().await?;
    assert!(failed
        .execute_unprepared("UPDATE commissioning_storage SET drafts=drafts-9999999")
        .await
        .is_err());
    assert!(failed
        .execute_unprepared("UPDATE commissioning_storage SET drafts=9223372036854775807")
        .await
        .is_err());
    assert!(failed
        .execute_unprepared("DELETE FROM commissioning_storage")
        .await
        .is_err());
    assert_eq!(audit(&failed).await?, final_state);
    failed.rollback().await?;
    db.close().await?;
    InstalledSqlite::initialize_at(installed.path()).await?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    let reopened = db.begin().await?;
    assert_eq!(audit(&reopened).await?, final_state);
    reopened.commit().await?;
    db.close().await?;
    Ok(())
}

#[test]
fn quoted_transfer_excludes_only_the_owning_proposal_and_preserves_other_reservations(
) -> Result<(), Box<dyn Error>> {
    // 24000 historical bytes, another 1200 bytes of onboarding material,
    // the current 900 byte form and a different 400 byte quick proposal.
    let live = Allocation {
        used: 26500,
        permanent: 24000,
        editing: 1300,
    };
    let transfer = || Transfer {
        quick: true,
        becomes_permanent: 300,
        released: 600,
    };
    let quote = live.publish(transfer(), 1000, 32768)?;
    assert_eq!((quote.projected, quote.permanent_after), (26900, 25300));
    assert_eq!(
        (quote.onboarding_reserve, quote.editing_reserve),
        (2896, 3696)
    );
    assert_eq!(quote.ceiling, 26176);
    assert_eq!(quote.shortfall(), 724);
    let lower = live.publish(transfer(), 276, 32768)?;
    assert!(lower.fits());
    assert_eq!(lower.remaining(), 0);
    assert!(live
        .publish(
            Transfer {
                quick: true,
                becomes_permanent: 701,
                released: 600
            },
            1,
            32768
        )
        .is_err());
    assert!(live.publish(transfer(), usize::MAX, 32768).is_err());
    Ok(())
}

#[tokio::test]
async fn either_workflow_can_use_its_reserve_and_lowering_policy_allows_retirement(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(installed.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    let maximum = 8192;
    for (first, second) in [
        (Activity::Onboarding, Activity::Editing),
        (Activity::Editing, Activity::Onboarding),
    ] {
        let tx = db.begin().await?;
        for (n, activity, bytes) in [(1, first, 7168), (2, second, 1024)] {
            let protocol = (activity == Activity::Onboarding).then_some("iec104");
            let width = bytes - 258;
            let result=tx.execute_raw(raw_sql!(Sqlite,r#"
                INSERT INTO commissioning_draft(
                    draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
                SELECT printf('%036d',{n}),installation_id,1,printf('%036d',{n}),zeroblob(32),{protocol},
                       1,'editing',json_quote(printf('%0*d',{width},1)),1,100 FROM gateway_boot
            "#)).await?;
            assert_eq!(result.rows_affected(), 1);
            Storage::finish(&tx, activity, maximum).await?;
            let stored = audit(&tx).await?;
            assert_eq!(stored.used, if n == 1 { 7168 } else { 8192 });
            assert!(matches!(
                stored.check(1, stored.bound(first, maximum)?),
                Err(NGError::Engineering(EngineeringError::Limit { .. }))
            ));
            if n == 1 {
                stored.check(1024, stored.bound(second, maximum)?)?;
            }
        }
        tx.execute_unprepared(
            "SAVEPOINT transfer; UPDATE commissioning_draft SET state='published'",
        )
        .await?;
        let sealed = audit(&tx).await?;
        assert_eq!(sealed.published, 8192);
        assert!(matches!(
            Storage::publish(&tx, maximum).await,
            Err(NGError::Engineering(EngineeringError::Limit {
                maximum: 6144,
                ..
            }))
        ));
        tx.execute_unprepared("ROLLBACK TO transfer; RELEASE transfer")
            .await?;
        let before = audit(&tx).await?;
        assert_eq!(before.published, 0);
        // A policy change must leave the operator a path out of pressure.
        tx.execute_unprepared("UPDATE commissioning_draft SET target=json_quote(printf('%05000d',1)) WHERE draft_id=printf('%036d',1)").await?;
        before.replace(&tx, 4096).await?;
        assert!(audit(&tx).await?.used > 4096);
        assert!(Storage::finish(&tx, second, 4096).await.is_err());
        tx.execute_unprepared("DELETE FROM commissioning_draft")
            .await?;
        assert_eq!(audit(&tx).await?.used, 0);
        tx.rollback().await?;
    }
    db.close().await?;
    Ok(())
}
