//! Inert transaction-read codecs only; no validator, verification, Session or control workflow.
use super::{
    fixture::{Fixture, TestResult},
    *,
};
use ng_gateway_runtime::admission::ByteBudget;
use sea_orm::TransactionTrait;
use std::mem;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_reads_match_complete_raw_fields_and_retire_their_own_results() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .route(
            &[(
                "route_snapshot",
                "'{\"text\":\"界\",\"array\":[1,null,true]}'",
            )],
            &[],
        )
        .await?;
    let original = ByteBudget::try_new(4 * 1024 * 1024)?;
    let initial = original.used_bytes();
    let receiving = Shared::try_new(&original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })?;
    let stable = original.used_bytes();
    let transaction = fixture.db.begin().await?;
    for _ in 0..3 {
        let expected = ControlAuthorityRepository::get(&transaction, Fixture::id()?)
            .await?
            .ok_or("raw authority")?;
        let actual = ControlAuthorityRepository::read_authority_transaction(
            &transaction,
            Fixture::id()?,
            &receiving,
        )
        .await?
        .ok_or("owned authority")?;
        assert_eq!(
            serde_json::to_value(&*actual)?,
            serde_json::to_value(expected)?
        );
        drop(actual);
        let expected = ControlAuthorityRepository::get_route(&transaction, 2.try_into()?)
            .await?
            .ok_or("raw route")?;
        let actual = ControlAuthorityRepository::read_route_transaction(
            &transaction,
            2.try_into()?,
            &receiving,
        )
        .await?
        .ok_or("owned route")?;
        assert_eq!(
            serde_json::to_value(&*actual)?,
            serde_json::to_value(expected)?
        );
        drop(actual);
        assert_eq!(receiving.bytes(), 0);
        assert_eq!(original.used_bytes(), stable);
    }
    assert!(ControlAuthorityRepository::read_route_transaction(
        &transaction,
        999.try_into()?,
        &receiving
    )
    .await?
    .is_none());
    let last =
        ControlAuthorityRepository::read_route_transaction(&transaction, 2.try_into()?, &receiving)
            .await?
            .ok_or("last route")?;
    drop(receiving);
    transaction.rollback().await?;
    fixture.close().await?;
    assert_eq!(last.route_snapshot["text"], "界");
    assert!(original.used_bytes() > initial);
    drop(last);
    assert_eq!(original.used_bytes(), initial);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_read_refusal_recovers_and_keeps_original_complete_field_errors() -> TestResult {
    // Each native projection has its own connection and column cache.
    for fields in [
        vec![("channel_id", "'bad-i32'"), ("route_snapshot", "'{'")],
        vec![("revision", "0"), ("route_snapshot", "'{'")],
    ] {
        let fixture = Fixture::new().await?;
        fixture.route(&fields, &[]).await?;
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let initial = original.used_bytes();
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })?;
        let transaction = fixture.db.begin().await?;
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("pressure")?;
        assert!(matches!(
            ControlAuthorityRepository::read_route_transaction(
                &transaction,
                2.try_into()?,
                &receiving
            )
            .await,
            Err(ControlError::ReceivingCapacity)
        ));
        drop(pressure);
        let expected = ControlAuthorityRepository::get_route(&transaction, 2.try_into()?)
            .await
            .err()
            .ok_or("raw route accepted corrupt fields")?;
        let actual = ControlAuthorityRepository::read_route_transaction(
            &transaction,
            2.try_into()?,
            &receiving,
        )
        .await
        .err()
        .ok_or("owned route accepted corrupt fields")?;
        assert_eq!(mem::discriminant(&actual), mem::discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        transaction.rollback().await?;
        drop(expected);
        drop(actual);
        drop(receiving);
        fixture.close().await?;
        assert_eq!(original.used_bytes(), initial);
    }
    Ok(())
}
