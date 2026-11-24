use std::path::Path;
use std::time::{Duration, Instant};

/// Polls `condition` every 10ms until it holds, returning whether it did
/// before `timeout`.
pub fn poll_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// [`poll_until`], panicking on timeout.
pub fn wait_until_for(what: &str, timeout: Duration, condition: impl FnMut() -> bool) {
    assert!(
        poll_until(timeout, condition),
        "timed out after {timeout:?} waiting for {what}"
    );
}

/// [`wait_until_for`] with a 10 second budget.
pub fn wait_until(what: &str, condition: impl FnMut() -> bool) {
    wait_until_for(what, Duration::from_secs(10), condition);
}

pub fn wait_for_path(path: &Path) {
    wait_until(&format!("{} to exist", path.display()), || path.exists());
}

pub fn wait_for_absence(path: &Path) {
    wait_until(&format!("{} to be removed", path.display()), || {
        !path.exists()
    });
}
