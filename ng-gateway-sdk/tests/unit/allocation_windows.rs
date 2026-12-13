use crate::measurement::ImageAllocationScope;
use std::thread;

#[test]
fn image_window_rejects_overlap_and_releases_ownership_after_cancellation() {
    let first = ImageAllocationScope::begin().expect("first image owner");
    assert!(ImageAllocationScope::begin().is_none());
    let second_thread = thread::spawn(|| {
        let independent = ImageAllocationScope::begin().expect("independent thread owner");
        assert!(independent.finish().is_some());
    });
    second_thread.join().expect("independent image worker");
    assert!(ImageAllocationScope::begin().is_none());
    drop(first);
    let successor = ImageAllocationScope::begin().expect("successor after cancellation");
    assert!(successor.finish().is_some());
    assert!(ImageAllocationScope::begin().is_some());
}
