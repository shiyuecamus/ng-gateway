use super::*;
use std::{io::Error as IoError, sync::Arc, thread};

#[test]
fn repeated_stop_and_late_ready_preserve_the_first_deadline() -> NGResult<()> {
    let deadline = ProcessDeadline::new(&General::default())?;
    let first = Instant::now() + Duration::from_millis(20);
    assert_eq!(deadline.stopping(first), first);
    assert!(!deadline.ready());
    assert_eq!(deadline.stopping(first + Duration::from_secs(5)), first);
    assert_eq!(deadline.stopping(first - Duration::from_millis(1)), first);
    assert_eq!(deadline.wait(), Some(Expired::Shutdown));
    deadline.retired();
    assert_eq!(deadline.wait(), Some(Expired::Shutdown));
    Ok(())
}

#[test]
fn startup_and_retirement_share_the_tighter_live_bound() -> NGResult<()> {
    let deadline = Arc::new(ProcessDeadline::new(&General {
        startup_timeout_ms: 15,
        ..General::default()
    })?);
    let start = deadline.startup();
    assert_eq!(deadline.stopping(start + Duration::from_secs(60)), start);
    let observed = Arc::clone(&deadline);
    let thread = thread::spawn(move || observed.wait());
    assert_eq!(
        thread
            .join()
            .map_err(|_| IoError::other("waiter panicked"))?,
        Some(Expired::Startup)
    );
    Ok(())
}

#[test]
fn confirmed_process_retirement_disarms_the_observer() -> NGResult<()> {
    let deadline = ProcessDeadline::new(&General::default())?;
    assert!(deadline.ready());
    let stop = Instant::now() + Duration::from_secs(60);
    assert_eq!(deadline.stopping(stop), stop);
    assert_eq!(deadline.retired(), Some(stop));
    assert_eq!(deadline.wait(), None);
    Ok(())
}
