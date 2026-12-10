use ego_core::event::time::{Clock, Timestamp};

/// A clock stopped at a scenario's chosen instant.
#[derive(Clone, Copy)]
pub struct FixedClock(pub Timestamp);

impl FixedClock {
    pub const fn at_millis(millis: u64) -> Self {
        Self(Timestamp::from_millis(millis))
    }
}

impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        self.0
    }
}

impl Default for FixedClock {
    fn default() -> Self {
        Self(Timestamp::EPOCH)
    }
}

/// A clock a test can move without sleeping.
pub struct AdvancingClock(std::sync::atomic::AtomicU64);

impl AdvancingClock {
    pub const fn at_millis(millis: u64) -> Self {
        Self(std::sync::atomic::AtomicU64::new(millis))
    }

    pub fn set_millis(&self, millis: u64) {
        self.0.store(millis, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn advance_millis(&self, millis: u64) {
        self.0
            .fetch_add(millis, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for AdvancingClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_millis(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }
}
