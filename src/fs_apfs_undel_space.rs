//! Read-only questions of the deleted file search about the space manager:
//! which blocks are in use, which are free, and which were freed lately but
//! are still marked in use until the free queue is flushed (their content is
//! untouched and nothing can take them yet).
//!
//! What real macOS volumes show (the images of `fixtures/undelete-apfs`): the
//! blocks a transaction frees are queued under its transaction id and stay
//! marked in use in the bitmap until the queue is flushed, which macOS does for
//! the entries of the transactions before the last two or three. A detached
//! volume therefore holds the last frees (tree nodes of older checkpoints and
//! the data blocks of what was removed last) in the queue and not in the bitmap.

use crate::disk::lax::le64;
use super::*;

/// `sm_fq[SFQ_MAIN]` of the space manager: count, tree object id.
const FQ_MAIN: usize = 0xf0;
use super::walk_free_queue;

impl Space {
    /// The ranges `(first block, count)` that the free queue of the main
    /// device holds, sorted. Empty when the queue is empty or unreadable
    /// (what is not listed is then simply counted as in use).
    pub(crate) fn pending(&self, c: &Container) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        if le64(&self.sm, FQ_MAIN) == 0 {
            return out;
        }
        // A queue too big is used as far as it was read.
        let _ = walk_free_queue(c, le64(&self.sm, FQ_MAIN + 8), false, |k, len| {
            if k.len() >= 16 {
                out.push((le64(k, 8), len.min(1 << 32)));
            }
            Ok(())
        });
        out.sort_unstable();
        out
    }

    /// How many blocks the space manager says the main free queue holds.
    #[cfg(test)]
    pub(crate) fn queued_count(&self) -> u64 {
        le64(&self.sm, FQ_MAIN)
    }

    /// Whether block `b` is marked in use (a block outside every chunk or in
    /// a bitmap that cannot be read counts as in use).
    pub(crate) fn is_used(&mut self, c: &Container, b: u64) -> bool {
        let Ok((ci, o)) = self.chunk_of(b) else { return true };
        if self.bitmap(c, ci).is_err() {
            return true;
        }
        self.chunks[ci]
            .bitmap
            .as_ref()
            .is_none_or(|bm| bm.get(o / 8).is_none_or(|x| x & (1 << (o % 8)) != 0))
    }

    /// Every run of blocks that is free now, in order, for one device (main):
    /// the bitmap runs and the blocks of the free queue. Stops after `max` bitmap runs.
    pub(crate) fn free_runs(&mut self, c: &Container, max: usize) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for i in 0..self.main_chunks {
            if self.chunks[i].free == 0 || out.len() >= max || self.bitmap(c, i).is_err() {
                continue;
            }
            let ch = &self.chunks[i];
            let Some(bm) = ch.bitmap.as_ref() else { continue };
            let mut run: Option<u64> = None;
            for b in 0..ch.blocks as usize {
                let used = bm.get(b / 8).is_none_or(|x| x & (1 << (b % 8)) != 0);
                match (used, run) {
                    (false, None) => run = Some(b as u64),
                    (true, Some(s)) => {
                        out.push((ch.addr + s, b as u64 - s));
                        run = None;
                    }
                    _ => {}
                }
            }
            if let Some(s) = run {
                out.push((ch.addr + s, u64::from(ch.blocks) - s));
            }
        }
        // The queued blocks are marked in use but are free now.
        out.extend(self.pending(c));
        out.sort_unstable();
        crate::ranges::coalesce(out, |m, &(s, l)| {
            let touches = s <= m.0.saturating_add(m.1);
            if touches {
                m.1 = m.1.max((s - m.0).saturating_add(l));
            }
            touches
        })
    }
}
