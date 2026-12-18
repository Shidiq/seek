//! FSEvents bindings. Phase 1 only needs the current event id; the watcher comes in
//! phase 2.

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventsGetCurrentEventId() -> u64;
}

/// The most recent FSEvents event id system-wide.
pub fn current_event_id() -> u64 {
    // SAFETY: no arguments, no preconditions; returns a plain integer.
    unsafe { FSEventsGetCurrentEventId() }
}
