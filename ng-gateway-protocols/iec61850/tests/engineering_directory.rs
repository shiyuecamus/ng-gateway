//! Actual pagination evidence cannot be replaced by a caller completeness assertion.

use ng_proto_iec61850::{
    engineering::{
        directory::{Name, Page, Stream},
        work::Work,
        FunctionalConstraint,
    },
    error::ProtocolError,
};
use std::error::Error;

#[test]
fn exact_pages_finish_only_after_original_continuation_and_terminal_evidence(
) -> Result<(), Box<dyn Error>> {
    let mut checkpoint = || Ok(());
    let mut work = Work::new(10_000, &mut checkpoint)?;
    let mut stream = Stream::new(32, 8192)?;
    stream.accept(
        Page {
            requested_after: None,
            names: &["GGIO1$EX$Ind"],
            more_follows: true,
            continue_after: Some("GGIO1$EX$Ind"),
        },
        &mut work,
    )?;
    assert!(stream.finish(&mut work).is_err());
    stream.accept(
        Page {
            requested_after: Some("GGIO1$EX$Ind"),
            names: &["GGIO1$ST$Ind", "GGIO1$ST$Ind$stVal"],
            more_follows: false,
            continue_after: None,
        },
        &mut work,
    )?;
    stream.finish(&mut work)?;
    assert_eq!(
        stream.names().collect::<Vec<_>>(),
        ["GGIO1$EX$Ind", "GGIO1$ST$Ind", "GGIO1$ST$Ind$stVal"]
    );
    assert!(
        matches!(Name::try_from("GGIO1$EX$Ind$dataNs")?, Name::Fcd(root) if root.logical_node=="GGIO1" && root.object=="Ind" && root.functional_constraint==FunctionalConstraint::Ex)
    );
    assert!(matches!(Name::try_from("LLN0$RP$events")?, Name::Other));
    assert!(matches!(Name::try_from("GGIO1$ST")?, Name::Prefix));
    Ok(())
}

#[test]
fn malformed_progress_order_budget_and_cancellation_never_grant_complete_evidence(
) -> Result<(), Box<dyn Error>> {
    for page in [
        Page {
            requested_after: Some("foreign"),
            names: &["A"],
            more_follows: false,
            continue_after: None,
        },
        Page {
            requested_after: None,
            names: &[],
            more_follows: true,
            continue_after: Some("A"),
        },
        Page {
            requested_after: None,
            names: &["A"],
            more_follows: true,
            continue_after: Some("B"),
        },
        Page {
            requested_after: None,
            names: &["B", "A"],
            more_follows: false,
            continue_after: None,
        },
        Page {
            requested_after: None,
            names: &["A", "A"],
            more_follows: false,
            continue_after: None,
        },
    ] {
        let mut checkpoint = || Ok(());
        let mut work = Work::new(10_000, &mut checkpoint)?;
        let mut stream = Stream::new(32, 8192)?;
        assert!(stream.accept(page, &mut work).is_err());
        assert!(stream
            .accept(
                Page {
                    requested_after: None,
                    names: &[],
                    more_follows: false,
                    continue_after: None
                },
                &mut work
            )
            .is_err());
        assert!(stream.finish(&mut work).is_err());
    }
    let mut checkpoint = || Ok(());
    let mut work = Work::new(10_000, &mut checkpoint)?;
    let mut stream = Stream::new(1, 8192)?;
    assert!(matches!(
        stream.accept(
            Page {
                requested_after: None,
                names: &["A", "B"],
                more_follows: false,
                continue_after: None
            },
            &mut work
        ),
        Err(ProtocolError::LimitExceeded { .. })
    ));
    assert!(stream.finish(&mut work).is_err());
    let mut stream = Stream::new(32, 16384)?;
    stream.accept(
        Page {
            requested_after: None,
            names: &["A", "B"],
            more_follows: false,
            continue_after: None,
        },
        &mut work,
    )?;
    let exact = stream.reserved_bytes();
    let mut limited = Stream::new(32, exact - 1)?;
    assert!(matches!(
        limited.accept(
            Page {
                requested_after: None,
                names: &["A", "B"],
                more_follows: false,
                continue_after: None
            },
            &mut work
        ),
        Err(ProtocolError::LimitExceeded { .. })
    ));
    assert!(limited.finish(&mut work).is_err());
    let mut calls = 0;
    let mut interrupted = || {
        calls += 1;
        if calls == 3 {
            Err(ProtocolError::Cancelled)
        } else {
            Ok(())
        }
    };
    let mut work = Work::new(10_000, &mut interrupted)?;
    let mut stream = Stream::new(32, 8192)?;
    assert!(matches!(
        stream.accept(
            Page {
                requested_after: None,
                names: &["A"],
                more_follows: false,
                continue_after: None
            },
            &mut work
        ),
        Err(ProtocolError::Cancelled)
    ));
    assert!(stream.finish(&mut work).is_err());
    Ok(())
}
