//! Lock acquisition that treats a poisoned lock as a fatal invariant violation.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};

#[track_caller]
#[expect(
    clippy::expect_used,
    reason = "a poisoned lock means another thread panicked mid-update"
)]
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("lock poisoned")
}

/// `None` when another thread holds the lock.
#[track_caller]
#[expect(
    clippy::panic,
    reason = "a poisoned lock means another thread panicked mid-update"
)]
pub(crate) fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Poisoned(_)) => panic!("lock poisoned"),
    }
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
