//! The retries and waits of a request.

use std::io::Write;
use std::time::Duration;

use super::Failure;
use crate::out::Out;

/// Waits of 1, 2 and 4 seconds.
const TRANSIENT_RETRIES: u32 = 3;
const THROTTLE_RETRIES: u32 = 10;
const DEFAULT_THROTTLE_WAIT: Duration = Duration::from_secs(10);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(600);
/// The longest sleep between two lines on stdout, which the host's no-output timeout watches.
const PAUSE_SLICE: Duration = Duration::from_secs(60);

pub(crate) trait Sleeper {
    fn sleep(&mut self, wait: Duration);
}

/// Sleeps the wait and up to a tenth more, so that clients told the same `Retry-After` do not
/// come back together.
pub(crate) struct ThreadSleeper;

impl Sleeper for ThreadSleeper {
    fn sleep(&mut self, wait: Duration) {
        use std::hash::{BuildHasher, Hasher};
        // std seeds each `RandomState` at random: a fraction without a crate for one number.
        let fraction = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish() as f64
            / u64::MAX as f64;
        std::thread::sleep(wait + wait.mul_f64(fraction / 10.0));
    }
}

/// The one retry path: a request is tried again after a transient failure and after a throttle.
pub(super) fn call<T, W: Write>(
    out: &mut Out<W>,
    sleeper: &mut impl Sleeper,
    what: &str,
    mut request: impl FnMut() -> Result<T, Failure>,
) -> Result<T, String> {
    let (mut transient, mut throttled) = (0, 0);
    loop {
        out.before_blocking(|| what.to_string())?;
        match request() {
            Ok(value) => return Ok(value),
            Err(Failure::Fatal(message) | Failure::Fewer(message)) => return Err(message),
            Err(Failure::Transient(message)) => {
                if transient == TRANSIENT_RETRIES {
                    return Err(format!("{message} (after {} tries)", transient + 1));
                }
                let wait = Duration::from_secs(1 << transient);
                out.log(
                    "warn",
                    &format!("{message}; trying again in {} s", wait.as_secs()),
                )?;
                pause(out, sleeper, wait)?;
                transient += 1;
            }
            Err(Failure::Throttled(after)) => {
                // A server that names no wait, or one gone by, still gets fewer requests.
                let backoff = match throttled {
                    0 => Duration::ZERO,
                    n => Duration::from_secs(1 << (n - 1).min(3)),
                };
                let wait = after.unwrap_or(DEFAULT_THROTTLE_WAIT).max(backoff);
                if wait > MAX_RETRY_AFTER {
                    return Err(format!(
                        "{what}: the server asks to wait {} s, longer than this plugin waits; the cursor is kept, so a later run continues",
                        wait.as_secs()
                    ));
                }
                if throttled == THROTTLE_RETRIES {
                    return Err(format!(
                        "{what}: the server still limits the rate after {THROTTLE_RETRIES} waits; the cursor is kept, so a later run continues"
                    ));
                }
                out.log(
                    "warn",
                    &format!(
                        "{what}: the server limits the rate; waiting {} s",
                        wait.as_secs()
                    ),
                )?;
                pause(out, sleeper, wait)?;
                throttled += 1;
            }
        }
    }
}

/// Sleeps `total` in pieces of at most `PAUSE_SLICE`, each a blocking operation of its own.
pub(super) fn pause<W: Write>(
    out: &mut Out<W>,
    sleeper: &mut impl Sleeper,
    total: Duration,
) -> Result<(), String> {
    let mut left = total;
    while !left.is_zero() {
        let slice = left.min(PAUSE_SLICE);
        out.before_blocking(|| format!("waiting, {} s left", left.as_secs()))?;
        sleeper.sleep(slice);
        left -= slice;
    }
    Ok(())
}
