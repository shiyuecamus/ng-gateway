use ng_proto_iec104::{
    frame::Function,
    link::{Due, Error, Link},
};
use std::time::Duration;

#[test]
fn confirmation_requires_real_activation_and_cannot_cross_t1() -> Result<(), Error> {
    let mut link = Link::new(
        Duration::from_millis(100),
        Duration::from_millis(200),
        Duration::ZERO,
    )?;
    assert_eq!(
        link.confirmed(Function::StartConfirmation, Duration::ZERO),
        Err(Error::Confirmation)
    );
    assert!(!link.active());
    link.prepare(Function::StartActivation)?;
    assert_eq!(
        link.confirmed(Function::StartConfirmation, Duration::ZERO),
        Err(Error::Confirmation)
    );
    link.written(Function::StartActivation, Duration::from_millis(1))?;
    assert_eq!(
        link.written(Function::StartActivation, Duration::from_millis(2)),
        Err(Error::Pending)
    );
    assert_eq!(link.due(Duration::from_millis(100))?, Due::None);
    assert_eq!(
        link.due(Duration::from_millis(101))?,
        Due::Expired(Function::StartActivation)
    );
    assert_eq!(
        link.confirmed(Function::StartConfirmation, Duration::from_millis(101)),
        Err(Error::Expired)
    );
    assert!(!link.active());
    Ok(())
}

#[test]
fn start_stop_and_idle_test_keep_independent_confirmation_ownership() -> Result<(), Error> {
    let mut link = Link::new(
        Duration::from_millis(100),
        Duration::from_millis(200),
        Duration::ZERO,
    )?;
    link.written(Function::StartActivation, Duration::ZERO)?;
    link.confirmed(Function::StartConfirmation, Duration::from_millis(1))?;
    assert!(link.active());
    assert_eq!(link.due(Duration::from_millis(201))?, Due::Test);
    link.written(Function::TestActivation, Duration::from_millis(201))?;
    link.traffic(Duration::from_millis(220))?;
    assert_eq!(
        link.due(Duration::from_millis(301))?,
        Due::Expired(Function::TestActivation)
    );
    link.confirmed(Function::TestConfirmation, Duration::from_millis(300))?;
    link.written(Function::StopActivation, Duration::from_millis(302))?;
    assert!(link.active());
    link.confirmed(Function::StopConfirmation, Duration::from_millis(303))?;
    assert!(!link.active());
    assert_eq!(link.traffic(Duration::from_millis(302)), Err(Error::Time));
    Ok(())
}
