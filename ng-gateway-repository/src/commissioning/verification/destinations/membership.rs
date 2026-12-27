//! A second transaction changes the subscription while the first selection is queued.
use super::Requested;
use ng_gateway_domain::error::NGError;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{ConnectionTrait, TransactionTrait};
use std::error::Error;

#[tokio::test]
async fn original_membership_and_revision_are_rechecked_before_installation(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(installed.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    db.execute_unprepared(r#"
        INSERT INTO plugin(id,name,plugin_type,version,boot_contract,sdk_version,size,path,checksum,metadata)
          VALUES (1,'case','case','1.0.0','boot','0.0.0-boot',0,'builtin://case','','{}');
        INSERT INTO app(id,plugin_id,name,config,retry_policy,queue_policy,status,desired_revision,applied_revision,configuration_state)
          VALUES (71,1,'A','{}','{}','{}',0,1,1,'active'),(72,1,'B','{}','{}','{}',0,8,8,'active');
        INSERT INTO device(id,channel_id,device_name,device_type)
          VALUES (1,35,'station-a','RTU'),(2,35,'station-b','RTU'),(3,36,'station-c','RTU');
        INSERT INTO app_sub(id,app_id,all_devices,device_ids,priority)
          VALUES (11,71,0,'[1]',5),(12,72,1,NULL,4);
    "#).await?;
    let read = db.begin().await?;
    let (original, targets) = Requested::prepare(&read, 35, &[71, 72]).await?;
    assert_eq!(targets, [(71, 1), (72, 8)]);
    assert!(Requested::prepare(&read, 36, &[71, 72]).await.is_err());
    read.commit().await?;
    for sql in [
        "UPDATE app_sub SET device_ids='[2]' WHERE id=11",
        "UPDATE app SET desired_revision=9,applied_revision=9 WHERE id=72",
        "UPDATE app SET desired_revision=9 WHERE id=72",
        "UPDATE app SET status=1 WHERE id=72",
        "UPDATE app_sub SET priority=9 WHERE id=12",
        "DELETE FROM app_sub WHERE id=11",
    ] {
        let writer = db.begin().await?;
        writer.execute_unprepared(sql).await?;
        assert!(
            matches!(
                original.recheck(&writer, 35).await,
                Err(NGError::ConfigurationConflict(_))
            ),
            "{sql}"
        );
        writer.rollback().await?;
        let unchanged = db.begin().await?;
        original.recheck(&unchanged, 35).await?;
        unchanged.commit().await?;
    }
    db.close().await?;
    Ok(())
}
