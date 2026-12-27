//! Deleted file recovery for XFS. Read only: the volume is never written.
//!
//! What XFS leaves behind, and how sure each source is:
//! - a freed inode keeps its times and its generation (one more than the
//!   file's); the kernel empties the mode, the size and the extent count, but
//!   the extent records (or the root of the block map) stay in the fork until
//!   the inode is used again. Size and kind are lost: they are estimated;
//! - an inode that is unlinked but still open (it is on the unlinked list of
//!   its AG) is complete: the file is intact until the volume is mounted;
//! - the log keeps older copies of the inode core and of its extent list or
//!   block map root, and of directory blocks: every record that verifies is
//!   read, in any cycle;
//! - an unlinked directory entry leaves its name, its inode number (the high
//!   half is overwritten) and its tag in the unused space of the block, and
//!   a short-form directory leaves what it shrank over;
//! - inode chunks and directory blocks that are in free space now are found
//!   by a look through it (a V5 one proves itself by its checksum and
//!   number).
//!
//! A block is called intact only when it is free now in the free-space tree,
//! no live inode or reverse mapping claims it, no other deleted file claims
//! it with a later deletion time, and (V5) it does not hold a metadata block
//! of its own address; a block still shared with a live file by a reference
//! count of two or more is intact too (copy on write never changes it). A
//! block that was used and freed again in between cannot be told from one that
//! was never touched: that is what the confidence says.

#[path = "fs_xfs_undel_dir.rs"]
mod dir;
#[path = "fs_xfs_undel_jrnl.rs"]
mod jrnl;
#[path = "fs_xfs_undel_judge.rs"]
mod judge;
#[path = "fs_xfs_undel_out.rs"]
mod out;
#[path = "fs_xfs_undel_scan.rs"]
mod scan;
#[path = "fs_xfs_undel_space.rs"]
mod space;
#[path = "fs_xfs_undel_sweep.rs"]
mod sweep;

use crate::fs_xfs::XfsFs;
use crate::undel_core::{Candidate, Native, Progress, Scan, Undelete, WriteReport};

/// One mapped piece of a recovered file.
#[derive(Clone, Copy, Debug)]
pub(super) struct XExt {
    /// First file block.
    pub off: u64,
    /// First filesystem block.
    pub block: u64,
    /// Blocks.
    pub len: u64,
    /// Preallocated, reads as zeros.
    pub unwritten: bool,
    /// Something else holds the blocks now: left as zeros.
    pub lost: bool,
}

/// What the copy of a candidate needs.
#[derive(Clone, Debug)]
pub(super) struct XfsNative {
    pub exts: Vec<XExt>,
}

impl Undelete for XfsFs {
    fn undelete_scan(&self, progress: Progress<'_>) -> crate::fs_core::Result<Scan> {
        scan::run(self, progress)
    }

    fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> crate::fs_core::Result<WriteReport> {
        out::write(self, c, file, cancel, done)
    }

    fn undelete_scope(&self) -> &'static str {
        "freed inodes, unlinked inodes, log, folder blocks and free space"
    }
}

/// Keeps `native` in a candidate.
pub(super) fn native(exts: Vec<XExt>) -> Native {
    Native::new(XfsNative { exts })
}
