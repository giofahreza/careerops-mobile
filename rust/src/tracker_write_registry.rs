use std::sync::atomic::{AtomicUsize, Ordering};

static ACTIVE_TRACKER_WRITES: AtomicUsize = AtomicUsize::new(0);

// `/api/run` registers evaluate and PDF operations before starting the CLI.
// The guard stays alive through report persistence or PDF rendering, index
// publication and tracker-ready marking. Tracker mutations consult the counter
// so a delete cannot race either in-flight write path.
pub(crate) struct TrackerWriteRegistration;

/// Register one in-flight `/api/run` operation that may update tracker data.
/// Drop the returned guard on every completion path.
pub(crate) fn register_tracker_write() -> TrackerWriteRegistration {
    ACTIVE_TRACKER_WRITES.fetch_add(1, Ordering::AcqRel);
    TrackerWriteRegistration
}

pub(crate) fn is_tracker_writing() -> bool {
    ACTIVE_TRACKER_WRITES.load(Ordering::Acquire) > 0
}

impl Drop for TrackerWriteRegistration {
    fn drop(&mut self) {
        ACTIVE_TRACKER_WRITES.fetch_sub(1, Ordering::AcqRel);
    }
}
