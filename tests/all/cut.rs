//! A disk source that stops accepting writes after a number of them, like a
//! pulled plug. The power-cut tests of every engine share it.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rawfscore::disk::{DiskSource, FileSource};

/// Stops accepting writes after `left` of them.
pub struct Cut {
    pub inner: FileSource,
    pub left: Arc<AtomicUsize>,
}

/// A disk file opened for writing that accepts `left` writes.
pub fn cut_source(path: &std::path::Path, left: usize) -> Cut {
    shared_cut_source(path, &Arc::new(AtomicUsize::new(left)))
}

/// The same, sharing the count of writes left with other sources (the
/// devices of one volume).
pub fn shared_cut_source(path: &std::path::Path, left: &Arc<AtomicUsize>) -> Cut {
    Cut {
        inner: FileSource::open_rw(path.to_str().unwrap()).expect("open rw"),
        left: left.clone(),
    }
}

impl DiskSource for Cut {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return self.inner.write_at(offset, buf);
        }
        if self
            .left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_err()
        {
            return Err(io::Error::other("power cut"));
        }
        self.inner.write_at(offset, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.inner.flush()
    }
    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }
}

/// A counting source that accepts `left` writes; the count is shared.
pub fn counted_cut_source(
    path: &std::path::Path,
    left: usize,
    count: &Arc<AtomicUsize>,
) -> CountedCut {
    CountedCut {
        inner: FileSource::open_rw(path.to_str().unwrap()).expect("open rw"),
        left: Arc::new(AtomicUsize::new(left)),
        count: count.clone(),
    }
}

/// The same, also counting the writes it was asked for (cut or not).
pub struct CountedCut {
    pub inner: FileSource,
    pub left: Arc<AtomicUsize>,
    pub count: Arc<AtomicUsize>,
}

impl DiskSource for CountedCut {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return self.inner.write_at(offset, buf);
        }
        self.count.fetch_add(1, Ordering::SeqCst);
        if self
            .left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_err()
        {
            return Err(io::Error::other("power cut"));
        }
        self.inner.write_at(offset, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.inner.flush()
    }
    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }
}

/// One round of a power-cut test: `img` is copied over `copy`, the copy is
/// opened with `open(copy, cut)` (the power fails after `cut` writes), `work`
/// runs on it and the engine is dropped. True when `work` got through.
pub fn cut_round<E>(
    img: &std::path::Path,
    copy: &std::path::Path,
    cut: usize,
    open: impl FnOnce(&std::path::Path, usize) -> E,
    work: impl FnOnce(&mut E) -> bool,
) -> bool {
    crate::sparse::copy(img, copy).expect("copy");
    let mut engine = open(copy, cut);
    work(&mut engine)
}

/// Runs `round(cut, label)` for `cut` = 0, 1, 2... (the power fails after
/// that many writes) until a round says the work finished, and returns that
/// `cut`. `limit` stops a work that never finishes.
pub fn until_done(what: &str, limit: usize, round: impl FnMut(usize, &str) -> bool) -> usize {
    until_done_by(what, limit, |cut| cut + 1, round)
}

/// The same, with `next` giving the cut after a cut (a long work can skip
/// cut points once the early ones have been tried).
pub fn until_done_by(
    what: &str,
    limit: usize,
    next: impl Fn(usize) -> usize,
    mut round: impl FnMut(usize, &str) -> bool,
) -> usize {
    let mut cut = 0;
    let began = std::time::Instant::now();
    loop {
        let when = format!("{what}: cut after {cut} writes");
        if round(cut, &when) {
            return cut;
        }
        assert!(cut < limit, "{what}: never finished ({} s of rounds)", began.elapsed().as_secs());
        cut = next(cut);
    }
}

/// Threads for the rounds of one power-cut test.
fn workers() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(4)
}

/// Runs `f` over `items` on a few threads. Each call must use its own files.
pub fn each<T: Sync>(items: &[T], f: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..workers() {
            s.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::SeqCst)) {
                    f(item);
                }
            });
        }
    });
}

/// `until_done` with a few cuts at a time: `round(cut, label)` says whether the
/// work finished and what it saw. Returns what was seen up to the first cut
/// that finished; rounds after it, run at the same time, are dropped. Each
/// round must use its own files.
pub fn until_done_par<R: Send>(
    what: &str,
    limit: usize,
    round: impl Fn(usize, &str) -> (bool, R) + Sync,
) -> Vec<R> {
    until_done_par_by(what, limit, |cut| cut + 1, round)
}

/// The same, with `next` giving the cut after a cut.
pub fn until_done_par_by<R: Send>(
    what: &str,
    limit: usize,
    next: impl Fn(usize) -> usize,
    round: impl Fn(usize, &str) -> (bool, R) + Sync,
) -> Vec<R> {
    let mut seen = Vec::new();
    let mut cut = 0;
    loop {
        let mut cuts = Vec::new();
        for _ in 0..workers() {
            cuts.push(cut);
            cut = next(cut);
        }
        let batch: Vec<(bool, R)> = std::thread::scope(|s| {
            let round = &round;
            let running: Vec<_> = cuts
                .iter()
                .map(|&cut| s.spawn(move || round(cut, &format!("{what}: cut after {cut} writes"))))
                .collect();
            running
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                .collect()
        });
        for (done, r) in batch {
            seen.push(r);
            if done {
                return seen;
            }
        }
        assert!(cut <= limit, "{what}: never finished");
    }
}
