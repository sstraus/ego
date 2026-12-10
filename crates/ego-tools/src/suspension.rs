//! Wall time this process spent stopped by job control (`Ctrl+Z`).
//!
//! A stopped process runs no timer, so a timeout measured on the monotonic
//! clock fires the moment the process is continued: the command finished, and
//! the report says it timed out. A deadline that must not charge that time
//! measures [`ActiveClock::elapsed`] instead of `Instant::elapsed`.

use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Ledger {
    /// Suspensions that have ended.
    finished: Duration,
    /// The suspension in progress, from the moment the stop was requested.
    began: Option<Instant>,
}

impl Ledger {
    const fn new() -> Self {
        Self {
            finished: Duration::ZERO,
            began: None,
        }
    }

    fn begin(&mut self, now: Instant) {
        self.began = Some(now);
    }

    fn finish(&mut self, now: Instant) {
        if let Some(began) = self.began.take() {
            self.finished += now.duration_since(began);
        }
    }

    /// Include a stop in progress so a reader can sample the clock after
    /// SIGCONT even if the stopping thread has yet to drop its guard.
    fn suspended(&self, now: Instant) -> Duration {
        self.finished
            + self
                .began
                .map_or(Duration::ZERO, |began| now.duration_since(began))
    }

    fn start_clock(&self, now: Instant) -> ActiveClock {
        ActiveClock {
            started: now,
            suspended_at_start: self.suspended(now),
        }
    }

    fn elapsed(&self, clock: &ActiveClock, now: Instant) -> Duration {
        let stopped = self.suspended(now).saturating_sub(clock.suspended_at_start);
        now.duration_since(clock.started).saturating_sub(stopped)
    }
}

static LEDGER: Mutex<Ledger> = Mutex::new(Ledger::new());

fn ledger() -> std::sync::MutexGuard<'static, Ledger> {
    LEDGER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Mark the stop about to be requested. Returns the guard that ends it.
pub fn begin() -> Suspension {
    ledger().begin(Instant::now());
    Suspension(())
}

/// Ends the suspension begun by [`begin`] when it is dropped, so every exit
/// from the stopped region closes the ledger.
#[derive(Debug)]
pub struct Suspension(());

impl Drop for Suspension {
    fn drop(&mut self) {
        ledger().finish(Instant::now());
    }
}

/// A stopwatch that does not run while the process is suspended.
#[derive(Debug, Clone, Copy)]
pub struct ActiveClock {
    started: Instant,
    suspended_at_start: Duration,
}

impl ActiveClock {
    pub fn start() -> Self {
        ledger().start_clock(Instant::now())
    }

    pub fn elapsed(&self) -> Duration {
        // Use the same timestamp for the wall interval and its suspended share.
        ledger().elapsed(self, Instant::now())
    }
}

#[cfg(test)]
mod tests;
