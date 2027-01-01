//! Original-generation working credit across a live source's repeated observations.

use ng_gateway_models::generation::{ConfigEpoch, SessionEpoch};
use ng_gateway_sdk::{
    admission::ByteBudget,
    ingress::{IngressError, IngressGeneration, IngressWork},
};

use std::error::Error;

#[test]
fn source_reuses_its_high_water_credit_when_the_global_budget_is_full() -> Result<(), Box<dyn Error>>
{
    let root69 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root69.checked_add(100).expect("test quota total"))
        .expect("test budget admission");
    let generation = IngressGeneration {
        config_epoch: ConfigEpoch::initial(),
        session_epoch: SessionEpoch::from_raw(2).expect("nonzero test epoch"),
    };
    let mut work = IngressWork::new(generation, &budget);
    assert_eq!(budget.used_bytes(), root69);
    work.ensure(generation, &budget, 40)?;
    let occupied = budget
        .reserve(60)
        .ok_or("remaining byte credit unavailable")?;
    work.ensure(generation, &budget, 40)?;
    assert_eq!(budget.used_bytes(), 100 + root69);
    assert!(matches!(
        work.ensure(generation, &budget, 41),
        Err(IngressError::BudgetExceeded {
            scope: "pending ingress bytes",
            limit
        }) if limit == budget.limit()
    ));
    assert_eq!(work.reserved_bytes(), 40);
    drop(occupied);
    work.ensure(generation, &budget, 41)?;
    assert_eq!(budget.used_bytes(), 41 + root69);
    // A smaller observation does not release the live source's planned capacity.
    work.ensure(generation, &budget, 1)?;
    assert_eq!(budget.used_bytes(), 41 + root69);
    drop(work);
    assert_eq!(budget.used_bytes(), root69);
    Ok(())
}

#[test]
fn work_cannot_follow_a_new_generation_or_substitute_another_byte_domain(
) -> Result<(), Box<dyn Error>> {
    let root70 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root70.checked_add(100).expect("test quota total"))
        .expect("test budget admission");
    let root71 = ByteBudget::control_bytes().expect("test root layout");
    let foreign = ByteBudget::try_new(root71.checked_add(100).expect("test quota total"))
        .expect("test budget admission");
    let generation = IngressGeneration {
        config_epoch: ConfigEpoch::initial(),
        session_epoch: SessionEpoch::from_raw(2).expect("nonzero test epoch"),
    };
    let mut work = IngressWork::new(generation, &budget);
    assert!(matches!(
        work.ensure(
            IngressGeneration {
                session_epoch: generation
                    .session_epoch
                    .checked_next()
                    .expect("test can advance session"),
                ..generation
            },
            &budget,
            10
        ),
        Err(IngressError::ObsoleteGeneration)
    ));
    assert!(matches!(
        work.ensure(generation, &foreign, 10),
        Err(IngressError::Unavailable)
    ));
    assert_eq!(budget.used_bytes(), root71);
    assert_eq!(foreign.used_bytes(), root71);
    work.ensure(generation, &budget, 10)?;
    assert_eq!(budget.used_bytes(), 10 + root71);
    Ok(())
}

/// Rejection returns only this attempt's growth; the last admitted capacity
/// remains available for the original source's next valid observation.
#[test]
fn rejected_attempt_rolls_back_to_the_original_successful_capacity() -> Result<(), Box<dyn Error>> {
    let root72 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root72.checked_add(100).expect("test quota total"))
        .expect("test budget admission");
    let generation = IngressGeneration {
        config_epoch: ConfigEpoch::initial(),
        session_epoch: SessionEpoch::from_raw(2).expect("nonzero test epoch"),
    };
    let mut work = IngressWork::new(generation, &budget);
    work.ensure(generation, &budget, 20)?;
    let before = work.reserved_bytes();
    work.ensure(generation, &budget, 40)?;
    work.rollback_to(before)?;
    assert_eq!(work.reserved_bytes(), 20);
    assert_eq!(budget.used_bytes(), 20 + root72);
    assert!(matches!(
        work.rollback_to(21),
        Err(IngressError::Unavailable)
    ));
    assert_eq!(budget.used_bytes(), 20 + root72);
    work.ensure(generation, &budget, 30)?;
    assert_eq!(budget.used_bytes(), 30 + root72);
    drop(work);
    assert_eq!(budget.used_bytes(), root72);
    Ok(())
}
