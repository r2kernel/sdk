//! Locks shared by the runtime modules.
use std::ops::{Deref, DerefMut};
use std::panic::AssertUnwindSafe;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Application code never runs under these locks, so a panic leaves no
/// half-changed value behind and the lock stays usable.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

/// Runs code of the author. A panic becomes an error with its text.
pub(crate) fn catch_panic<T>(action: impl FnOnce() -> Result<T>) -> Result<T> {
    // The values the action could leave half changed belong to the author,
    // who sees them again only through their own locks.
    std::panic::catch_unwind(AssertUnwindSafe(action)).unwrap_or_else(|panic| {
        let text = panic.downcast_ref::<&str>().map(|text| text.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic without a text".into());
        Err(Error::Runtime(format!("panicked: {text}")))
    })
}

/// Waits at most `longest` for the end of a thread and returns whether it
/// ended. A thread that code of the author holds goes on without its handle.
pub(crate) fn join_within(thread: JoinHandle<()>, longest: Duration) -> bool {
    let deadline = Instant::now() + longest;
    while !thread.is_finished() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    // A panic was reported where it happened.
    let _ = thread.join();
    true
}

/// A value for one user at a time, with a bounded wait for it.
pub(crate) struct Slot<T> {
    value: Mutex<Option<T>>,
    returned: Condvar,
}

impl<T> Slot<T> {
    pub fn new(value: T) -> Self {
        Self { value: Mutex::new(Some(value)), returned: Condvar::new() }
    }

    /// The value, or `None` when another thread still has it at `deadline`.
    pub fn take_until(&self, deadline: Instant) -> Option<SlotGuard<'_, T>> {
        let mut value = lock(&self.value);
        loop {
            if let Some(taken) = value.take() {
                return Some(SlotGuard { slot: self, value: Some(taken) });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            value = self.returned.wait_timeout(value, remaining).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

/// The value of a [`Slot`], given back on drop.
pub(crate) struct SlotGuard<'a, T> {
    slot: &'a Slot<T>,
    value: Option<T>,
}

impl<T> Deref for SlotGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value.as_ref().expect("present until drop")
    }
}

impl<T> DerefMut for SlotGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_mut().expect("present until drop")
    }
}

impl<T> Drop for SlotGuard<'_, T> {
    fn drop(&mut self) {
        *lock(&self.slot.value) = self.value.take();
        self.slot.returned.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_has_one_user_and_a_bounded_wait() {
        let slot = Slot::new(1);
        let mut first = slot.take_until(Instant::now()).unwrap();
        assert!(slot.take_until(Instant::now() + Duration::from_millis(20)).is_none());
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| *slot.take_until(Instant::now() + Duration::from_secs(5)).unwrap());
            std::thread::sleep(Duration::from_millis(20));
            *first += 1;
            drop(first);
            assert_eq!(waiting.join().unwrap(), 2);
        });
    }
}
