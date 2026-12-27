//! What the program is doing, in one place: every operation that runs on a
//! thread of its own (or holds the window busy) is counted here.
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[derive(Clone, Copy)]
pub enum Op {
    /// A job of the worker thread.
    Job,
    /// A job that changes the volume, not yet over.
    Change,
    /// The window reads the volume apart.
    Read,
    /// A drag of ours is in the air.
    Drag,
    /// Files being copied out for another program.
    Copy,
    /// Files being handed to another window of the program.
    Send,
    /// The folders of a drag being listed ahead.
    List,
    /// Deleted files being copied out.
    Recover,
}

static COUNTS: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];

pub fn begin(op: Op) {
    COUNTS[op as usize].fetch_add(1, Relaxed);
}

/// Never below zero, whatever arrives.
pub fn end(op: Op) {
    let _ = COUNTS[op as usize].try_update(Relaxed, Relaxed, |n| n.checked_sub(1));
}

/// For an operation of which there is one at a time.
pub fn set(op: Op, on: bool) {
    COUNTS[op as usize].store(usize::from(on), Relaxed);
}

pub fn on(op: Op) -> bool {
    COUNTS[op as usize].load(Relaxed) > 0
}
