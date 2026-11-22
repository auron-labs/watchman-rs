//! Lock acquisition that treats a poisoned lock as a fatal invariant violation.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

#[track_caller]
#[expect(
    clippy::expect_used,
    reason = "a poisoned lock means another thread panicked mid-update"
)]
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("lock poisoned")
}

#[track_caller]
#[expect(
    clippy::expect_used,
    reason = "a poisoned lock means another thread panicked mid-update"
)]
pub(crate) fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().expect("lock poisoned")
}

#[track_caller]
#[expect(
    clippy::expect_used,
    reason = "a poisoned lock means another thread panicked mid-update"
)]
pub(crate) fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().expect("lock poisoned")
}
