//! One way to take a lock in this program: a lock whose holder panicked is
//! used all the same. Every state kept behind a `Mutex` here is changed in
//! one step or can be read again from the disk, so the data of a poisoned
//! lock is still good, and refusing it would only turn one failure into
//! many.
use std::sync::{Mutex, MutexGuard};

/// Locks `m`, going on with the data of a lock whose holder panicked.
pub fn unpoisoned<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
