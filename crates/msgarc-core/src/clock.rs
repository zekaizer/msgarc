//! The wall clock, behind a trait so that tests can replace it.

/// Milliseconds since the Unix epoch, UTC.
pub trait Clock {
    fn now_ms(&self) -> i64;

    /// Notified when the time jumps instead of passing. The scheduler sleeps until the next due
    /// time by the real clock; a clock that a test sets wakes it through this.
    fn changed(&self) -> Option<&tokio::sync::Notify> {
        None
    }

    /// The local time zone: the scheduler reads `at` times in it, and queries, `prune`, the embed
    /// stage and `status` read and show local times in it. The system's can change while the daemon
    /// runs.
    fn time_zone(&self) -> jiff::tz::TimeZone {
        jiff::tz::TimeZone::system()
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX)
    }
}

/// A clock that stands still until a test sets it, in the system's time zone until a test sets
/// another.
#[cfg(test)]
pub(crate) struct ManualClock {
    now: std::sync::atomic::AtomicI64,
    changed: tokio::sync::Notify,
    zone: std::sync::Mutex<jiff::tz::TimeZone>,
}

#[cfg(test)]
impl ManualClock {
    pub(crate) fn at(now: jiff::Timestamp) -> ManualClock {
        ManualClock {
            now: std::sync::atomic::AtomicI64::new(now.as_millisecond()),
            changed: tokio::sync::Notify::new(),
            zone: std::sync::Mutex::new(jiff::tz::TimeZone::system()),
        }
    }

    /// Moves the clock to `zone`, as a laptop that travels, and wakes the scheduler as `set` does.
    pub(crate) fn set_zone(&self, zone: jiff::tz::TimeZone) {
        *self.zone.lock().unwrap() = zone;
        self.changed.notify_one();
    }

    pub(crate) fn set(&self, now: jiff::Timestamp) {
        self.now
            .store(now.as_millisecond(), std::sync::atomic::Ordering::SeqCst);
        // A stored permit: a scheduler that is not waiting yet sees the change when it next waits.
        self.changed.notify_one();
    }
}

#[cfg(test)]
impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.now.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn changed(&self) -> Option<&tokio::sync::Notify> {
        Some(&self.changed)
    }

    fn time_zone(&self) -> jiff::tz::TimeZone {
        self.zone.lock().unwrap().clone()
    }
}
