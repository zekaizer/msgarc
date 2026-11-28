//! The wall clock, behind a trait so that tests can replace it.

/// Milliseconds since the Unix epoch, UTC.
pub trait Clock {
    fn now_ms(&self) -> i64;

    /// Notified when the time jumps instead of passing. The scheduler sleeps until the next due
    /// time by the real clock; a clock that a test sets wakes it through this.
    fn changed(&self) -> Option<&tokio::sync::Notify> {
        None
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

/// A clock that stands still until a test sets it.
#[cfg(test)]
pub(crate) struct ManualClock {
    now: std::sync::atomic::AtomicI64,
    changed: tokio::sync::Notify,
}

#[cfg(test)]
impl ManualClock {
    pub(crate) fn at(now: jiff::Timestamp) -> ManualClock {
        ManualClock {
            now: std::sync::atomic::AtomicI64::new(now.as_millisecond()),
            changed: tokio::sync::Notify::new(),
        }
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
}
