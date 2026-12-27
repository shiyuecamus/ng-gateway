//! Millisecond-precise visibility and reclamation share the same half-open interval.

use super::Retirement;
use crate::commissioning::read;
use ng_gateway_domain::domain::commissioning::List;
use ng_gateway_test_support::sqlite::InstalledSqlite;
use sea_orm::{raw_sql, ConnectionTrait, TransactionTrait};
use std::error::Error;
use uuid::Uuid;

#[tokio::test]
async fn exact_expiry_hides_the_entry_and_releases_it_in_the_same_millisecond(
) -> Result<(), Box<dyn Error>> {
    let installed = InstalledSqlite::new().await?;
    let config = InstalledSqlite::config(installed.path())?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    let expiry = 1_800_000_000_100_i64;
    for (at, visible) in [
        (expiry - 1, true),
        (expiry, false),
        (expiry + 1, false),
        (expiry + 800, false),
    ] {
        let tx = db.begin().await?;
        let id = Uuid::new_v4().to_string();
        tx.execute_raw(raw_sql!(Sqlite,r#"
            INSERT INTO commissioning_draft
                (draft_id,installation_id,owner,request_id,request_digest,protocol,revision,state,target,created_ms,expires_ms)
            SELECT {id},installation_id,1,{id},zeroblob(32),'iec104',1,'editing',json_object(),1,{expiry}
              FROM gateway_boot
        "#)).await?;
        for list in [List::Recent, List::Editable { before: None }] {
            let page = read::directory(&tx, 1, list, at).await?;
            assert_eq!(page.items.len(), usize::from(visible));
        }
        assert_eq!(Retirement::Expired.page(&tx, 16, at).await?, !visible);
        let count = tx
            .query_one_raw(raw_sql!(
                Sqlite,
                "SELECT count(*) AS n FROM commissioning_draft WHERE draft_id={id}"
            ))
            .await?
            .ok_or("missing count")?
            .try_get::<i64>("", "n")?;
        assert_eq!(count, i64::from(visible));
        tx.rollback().await?;
    }
    db.close().await?;
    Ok(())
}
