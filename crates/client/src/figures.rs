//! How long apps here wait for the server, and what they get from it, for the overlay.

use std::{
    sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
    time::{Duration, Instant},
};

use lift::Reads;

static HERE: AtomicU64 = AtomicU64::new(0);
static FETCHED: AtomicU64 = AtomicU64::new(0);
static WAITS: AtomicU32 = AtomicU32::new(0);
/// Microseconds.
static LONGEST: AtomicU64 = AtomicU64::new(0);

/// An app has read something that was on this PC.
pub fn here(bytes: usize) {
    HERE.fetch_add(bytes as u64, Relaxed);
}

/// An app has read something that came from the server just now.
pub fn fetched(bytes: usize) {
    FETCHED.fetch_add(bytes as u64, Relaxed);
}

/// An app has waited for an answer of the server.
pub fn waited(since: Instant) {
    WAITS.fetch_add(1, Relaxed);
    LONGEST.fetch_max(since.elapsed().as_micros() as u64, Relaxed);
}

/// All of it since the last time.
pub fn take(rtt: Duration) -> Reads {
    Reads {
        here: HERE.swap(0, Relaxed),
        fetched: FETCHED.swap(0, Relaxed),
        waits: WAITS.swap(0, Relaxed),
        longest: LONGEST.swap(0, Relaxed) as f32 / 1000.0,
        rtt: rtt.as_secs_f32() * 1000.0,
    }
}
