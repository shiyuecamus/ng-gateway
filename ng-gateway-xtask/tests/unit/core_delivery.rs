//! The selected application must confirm the new generation and the delayed PUBACK independently.
use super::{Probe, ACK_MARKER, GENERATION_MARKER};
use anyhow::Result as AnyhowResult;

#[test]
fn a_previous_generation_or_repeated_ack_cannot_confirm_new_delivery() -> AnyhowResult<()> {
    let hash = "1".repeat(64);
    let observed=format!("{GENERATION_MARKER}\tchecksum={hash}\told_key=0:1\tnew_key=0:2\told_cfg_epoch=3\tnew_cfg_epoch=4\tacks_v1=2\tacks_v2=4");
    Probe::Generation.review(&observed, &hash)?;
    for (old, new) in [
        ("0:2", "0:1"),
        ("0:2", "1:2"),
        ("new_cfg_epoch=4", "new_cfg_epoch=3"),
        ("acks_v2=4", "acks_v2=3"),
        ("acks_v1=2", "acks_v1=0"),
        ("acks_v1=2", "acks_v1=18446744073709551615"),
        ("acks_v2=", "acks_v1="),
    ] {
        assert!(
            Probe::Generation
                .review(&observed.replace(old, new), &hash)
                .is_err(),
            "{old} -> {new}"
        );
    }
    assert!(Probe::Generation
        .review(&observed, &"2".repeat(64))
        .is_err());
    assert!(Probe::Generation
        .review(&format!("{observed}\n{observed}"), &hash)
        .is_err());
    let held=format!("{ACK_MARKER}\t{hash}\t1\t1\tregistered-persisted-image-and-app\tzero-before-puback\tone-after-puback\tjoined-stop-and-repeated-stop");
    Probe::Puback.review(&held, &hash)?;
    for (old, new) in [
        ("zero-before", "one-before"),
        ("one-after", "zero-after"),
        ("joined-stop-and-repeated-stop", "joined-stop"),
        ("\t1\t1\t", "\t0\t1\t"),
    ] {
        assert!(Probe::Puback
            .review(&held.replace(old, new), &hash)
            .is_err());
    }
    assert!(Probe::Puback.review(&observed, &hash).is_err());
    assert!(Probe::Generation.review(&held, &hash).is_err());
    Ok(())
}
