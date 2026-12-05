use super::ObservationRun;
use std::{
    env, fs,
    io::{Error as IoError, Result as StdResult},
};
use uuid::Uuid;

#[test]
fn observation_status_records_outcome() -> StdResult<()> {
    for (gateway, setup, expected) in [
        (true, Ok(()), "complete\n"),
        (
            true,
            Err(IoError::other("unavailable marker")),
            "measurement_failed\n",
        ),
        (false, Ok(()), "not_flushed\n"),
    ] {
        let status = env::temp_dir().join(format!("gateway-observation-{}", Uuid::new_v4()));
        ObservationRun {
            destination: Some(status.clone()),
            setup,
        }
        .finish(gateway);
        let outcome = fs::read_to_string(&status)?;
        fs::remove_file(status)?;
        assert_eq!(outcome, expected);
    }
    Ok(())
}
