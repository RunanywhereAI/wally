//! A launch retry shared by the harnesses that exec a script they just wrote.
//!
//! A script written a moment ago can still be open for writing in a process
//! forked in between, and the kernel refuses to exec it until that process
//! execs. Each harness that writes a launcher script hit this and grew its own
//! copy of the same loop; this is that loop, in one place, with the behaviour
//! under test.

use std::time::Duration;

/// Total time a busy executable is retried for, and how long between tries.
const RETRY_BUDGET: Duration = Duration::from_millis(1_000);
const RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// Calls `start`, retrying while the kernel reports the program busy.
///
/// Bounded by [`RETRY_BUDGET`] rather than by an attempt count, so a change to
/// the interval cannot silently stretch how long a person waits for a harness
/// that will never start. Any other error is returned at once: this retries one
/// specific race, not failure in general.
pub fn retry_busy<T>(mut start: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let deadline = std::time::Instant::now() + RETRY_BUDGET;
    loop {
        match start() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                if std::time::Instant::now() >= deadline {
                    return Err(error);
                }
                std::thread::sleep(RETRY_INTERVAL);
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn busy() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::ExecutableFileBusy, "text file busy")
    }

    #[test]
    fn a_busy_executable_is_retried_and_then_run() {
        let attempts = Cell::new(0);
        let result = retry_busy(|| {
            attempts.set(attempts.get() + 1);
            match attempts.get() {
                1..=3 => Err(busy()),
                _ => Ok("ran"),
            }
        });
        assert_eq!(result.unwrap(), "ran");
        assert_eq!(attempts.get(), 4, "three refusals, then the run");
    }

    #[test]
    fn a_first_attempt_that_works_is_not_retried() {
        let attempts = Cell::new(0);
        let result = retry_busy(|| {
            attempts.set(attempts.get() + 1);
            Ok("ran")
        });
        assert_eq!(result.unwrap(), "ran");
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn any_other_error_is_returned_without_retrying() {
        let attempts = Cell::new(0);
        let result: std::io::Result<()> = retry_busy(|| {
            attempts.set(attempts.get() + 1);
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such file",
            ))
        });
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            attempts.get(),
            1,
            "a missing program is not the race this retries"
        );
    }

    #[test]
    fn a_permanently_busy_executable_gives_up_at_the_budget() {
        let started = std::time::Instant::now();
        let attempts = Cell::new(0);
        let result: std::io::Result<()> = retry_busy(|| {
            attempts.set(attempts.get() + 1);
            Err(busy())
        });
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::ExecutableFileBusy
        );
        let waited = started.elapsed();
        assert!(
            waited >= RETRY_BUDGET && waited < RETRY_BUDGET * 3,
            "gave up after {waited:?}, which is not the {RETRY_BUDGET:?} budget"
        );
        assert!(
            attempts.get() > 1,
            "a busy executable is retried, not refused outright"
        );
    }
}
