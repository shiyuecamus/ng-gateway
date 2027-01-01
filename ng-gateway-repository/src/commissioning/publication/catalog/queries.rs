//! Real SQLite plans and last-adoption identity checks on the installed schema.

use super::{public, Addressed, Protocol, ACCEPTED};
use crate::persistence::{
    device::Model as DeviceModel,
    integer_enum::{AccessMode, DataPointType, DataType, Status},
    point::Model as PointModel,
};
use futures_util::TryStreamExt;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, StreamTrait, TransactionTrait,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    error::Error,
    time::{Duration, Instant},
};

const HISTORY_SCAN:&str="SELECT m.kind,m.device_id,m.target_id,m.source_id,m.ordinal,c.descriptor
    FROM configuration_member m JOIN commissioning_candidate c ON c.source_id=m.source_id AND c.ordinal=m.ordinal
    WHERE m.channel_id=? AND m.revision=(SELECT max(last.revision) FROM configuration_member last
        WHERE last.channel_id=m.channel_id AND last.kind=m.kind AND last.target_id=m.target_id)";

fn query(sql: &str) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Sqlite, sql, [8.into()])
}

async fn seed(db: &DatabaseConnection) -> Result<(), Box<dyn Error>> {
    let tx = db.begin().await?;
    for sql in [
        "INSERT INTO device(id,channel_id,device_name,device_type) VALUES(9,8,'station','RTU'),(10,8,'other','RTU')",
        "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<10000)
         INSERT INTO point(id,device_id,name,key,driver_config) SELECT n,9,CAST(n AS TEXT),'p'||n,'{}' FROM ids",
        r#"INSERT INTO action(id,device_id,name,command,inputs,target)
         VALUES (1,9,'control','switch','[]','{"kind":"parameters"}')"#,
        "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<10)
        INSERT INTO commissioning_draft(draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
        SELECT printf('%036d',n),installation_id,1,printf('%036d',n),zeroblob(32),'iec104',1,'published','{}',1,9000000000000 FROM gateway_boot,ids",
        "INSERT INTO commissioning_source(source_id,draft_id,draft_revision,sealed,kind,label,digest,scope,entries,charged_bytes,complete,gaps,created_ms)
        SELECT draft_id,draft_id,1,1,'manual','fixture',zeroblob(32),'{}',10001,1,1,0,1 FROM commissioning_draft",
        "INSERT INTO commissioning_candidate(source_id,ordinal,parent,native_id,purpose,bulk_read,label,descriptor)
         SELECT source_id,p.id,'9',p.key,'point',1,p.name,json_object('version',cast(source_id AS INTEGER),'point',p.id)
         FROM commissioning_source CROSS JOIN point p",
        "INSERT INTO commissioning_candidate(source_id,ordinal,parent,native_id,purpose,bulk_read,label,descriptor)
         SELECT source_id,10001,'9','switch','action',0,'switch','{}' FROM commissioning_source",
        "INSERT INTO channel_revision(channel_id,revision,topology_digest,content_digest,content,content_bytes,created_ms)
         SELECT 8,cast(draft_id AS INTEGER),zeroblob(32),zeroblob(32),x'01',1,1 FROM commissioning_draft",
        "INSERT INTO configuration_change SELECT draft_id,1,draft_id,1,draft_id,zeroblob(32),zeroblob(32),1 FROM commissioning_draft",
        "INSERT INTO configuration_change_channel(change_id,channel_id,desired,applications,strategy)
         SELECT draft_id,8,CAST(draft_id AS INTEGER),'[]','disabled' FROM commissioning_draft",
        "INSERT INTO configuration_member(change_id,revision,channel_id,device_id,kind,target_id,source_id,ordinal,business_key,rebind,collect)
         SELECT source_id,CAST(source_id AS INTEGER),8,9,purpose,CASE purpose WHEN 'action' THEN 1 ELSE ordinal END,
            source_id,ordinal,native_id,0,bulk_read FROM commissioning_candidate
         WHERE (ordinal<>7 OR CAST(source_id AS INTEGER)<=3) AND (ordinal<>10001 OR CAST(source_id AS INTEGER)<=2)",
    ]{tx.execute_unprepared(sql).await?;}
    tx.commit().await?;
    Ok(())
}

type History = HashMap<(String, i32), (String, i32, String)>;
async fn read(db: &DatabaseConnection, sql: &str) -> Result<(History, Duration), Box<dyn Error>> {
    let start = Instant::now();
    let mut entries = History::new();
    let tx = db.begin().await?;
    let mut rows = tx.stream_raw(query(sql)).await?;
    while let Some(item) = rows.try_next().await? {
        assert_eq!(item.try_get::<i32>("", "device_id")?, 9);
        let key = (item.try_get("", "kind")?, item.try_get("", "target_id")?);
        let entry = (
            item.try_get("", "source_id")?,
            item.try_get("", "ordinal")?,
            item.try_get("", "descriptor")?,
        );
        assert!(entries.insert(key, entry).is_none());
    }
    drop(rows);
    tx.commit().await?;
    Ok((entries, start.elapsed()))
}

#[tokio::test]
async fn seek_latest_declared_member_for_current_owner_and_role() -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(installed.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    seed(&db).await?;
    let (repo, reader) = InstalledSqlite::open_at_with_reader_pool(installed.path()).await?;
    let plan = reader
        .query_all_raw(query(&format!("EXPLAIN QUERY PLAN {ACCEPTED}")))
        .await?
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(3))
        .collect::<Result<Vec<_>, _>>()?;
    eprintln!("adoption plan {plan:?}");
    assert!(plan.iter().any(
        |step| step.contains("member_baseline") && step.contains("target_id=? AND revision=?")
    ));
    assert!(!plan
        .iter()
        .any(|step| step.starts_with("SCAN m") || step.contains("TEMP B-TREE")));
    let mut scan = Vec::new();
    let mut seek = Vec::new();
    for round in 0..6 {
        let ((a, old), (b, current)) = if round % 2 == 0 {
            (
                read(&reader, HISTORY_SCAN).await?,
                read(&reader, ACCEPTED).await?,
            )
        } else {
            let second = read(&reader, ACCEPTED).await?;
            (read(&reader, HISTORY_SCAN).await?, second)
        };
        assert_eq!(a, b);
        assert_eq!(b.len(), 10001);
        assert_eq!(b[&("action".into(), 1)].0, format!("{:036}", 2));
        for id in 1..=10000 {
            let (source, ordinal, _) = &b[&("point".into(), id)];
            assert_eq!(*ordinal, id);
            assert_eq!(source, &format!("{:036}", if id == 7 { 3 } else { 10 }));
        }
        if round > 0 {
            scan.push(old);
            seek.push(current);
        }
    }
    scan.sort_unstable();
    seek.sort_unstable();
    eprintln!(
        "10k targets, 10 revisions, median transaction all-history {:?}, indexed {:?}",
        scan[2], seek[2]
    );
    db.execute_unprepared("DELETE FROM point WHERE id=8")
        .await?;
    db.execute_unprepared("UPDATE point SET device_id=10 WHERE id=9")
        .await?;
    let (latest, _) = read(&reader, ACCEPTED).await?;
    assert_eq!(latest.len(), 9999);
    assert!(
        !latest.contains_key(&("point".into(), 8)) && !latest.contains_key(&("point".into(), 9))
    );
    drop(reader);
    db.close().await?;
    repo.close().await?;
    Ok(())
}

#[test]
fn each_review_column_keeps_its_own_station_scope_and_the_complete_private_binding(
) -> Result<(), Box<dyn Error>> {
    let owner = |ca| DeviceModel {
        id: 17,
        channel_id: 1,
        device_name: "Breaker A".into(),
        device_type: "RTU".into(),
        status: Status::Enabled,
        driver_config: Some(json!({"ca":ca})),
    };
    let point = PointModel {
        id: 71,
        device_id: 17,
        name: "Position".into(),
        key: "switch".into(),
        r#type: DataPointType::Telemetry,
        data_type: DataType::Boolean,
        access_mode: AccessMode::ReadWrite,
        unit: None,
        min_value: None,
        max_value: None,
        transform_data_type: None,
        transform_offset: None,
        transform_scale: None,
        transform_negate: false,
        driver_config: json!({"ioa":65537,"typeId":1,"write":{"ioa":777,"typeId":45,"controlMode":"direct"}}),
    };
    let initial = Addressed::point(Protocol::Iec104, &owner(4660), &point)?;
    let moved = Addressed::point(Protocol::Iec104, &owner(8888), &point)?;
    assert!(initial != moved);
    for (expected, row) in [("4660:65537:1", initial), ("8888:65537:1", moved)] {
        let original = public(&row)?;
        let data: Value = serde_json::from_str(original.get())?;
        assert_eq!(data["native_id"], expected);
        assert_eq!(data["driver_config"], point.driver_config);
        assert_eq!(data["device_id"], 17);
        assert_eq!(data["access_mode"], 2);
    }
    let mut wrong = owner(4660);
    wrong.id = 18;
    assert!(Addressed::point(Protocol::Iec104, &wrong, &point).is_err());
    assert!(Addressed::point(Protocol::Iec104, &owner(65535), &point).is_err());
    Ok(())
}
