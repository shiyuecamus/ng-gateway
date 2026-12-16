//! One partition belongs to one newly created topic in the isolated broker.
use super::{offset, processed};
use anyhow::Result as AnyhowResult;

#[test]
fn reject_wrong_partition_foreign_topic_and_ambiguous_consumer_total() -> AnyhowResult<()> {
    let name = "foundation-mapped-live-a";
    assert_eq!(offset(name, &format!("{name}:0:0"))?, 0);
    assert_eq!(offset(name, &format!("{name}:0:20000"))?, 20_000);
    for wrong in [
        "foreign:0:9",
        "foundation-mapped-live-a:1:9",
        "foundation-mapped-live-a:0:-9",
        "foundation-mapped-live-a:0:+9",
        "foundation-mapped-live-a:0:20001",
        "foundation-mapped-live-a:0:9\nfoundation-mapped-live-a:0:9",
    ] {
        assert!(offset(name, wrong).is_err(), "{wrong}");
    }
    let right = "Processed a total of 9 messages";
    processed(9, right)?;
    for wrong in [
        "Processed a total of 10 messages",
        "processed a total of 9 messages",
        "Processed a total of 9 messages\nProcessed a total of 8 messages",
        "",
    ] {
        assert!(processed(9, wrong).is_err(), "{wrong}");
    }
    Ok(())
}
